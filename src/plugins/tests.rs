use super::*;
#[cfg(windows)]
#[test]
fn disabling_rechecks_child_permissions_even_when_the_parent_is_private() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    adopt(&root, "Shop");
    toggle(&root, "Shop", false).unwrap();
    toggle(&root, "Shop", true).unwrap();
    let live = folder(&root, "Shop", true);
    let previous = root_id(&live).unwrap();
    // A same-volume rename preserves a file's previous access policy.
    let external = root.join("outside.db");
    fs::write(&external, b"progress").unwrap();
    paths::rename_new(&external, &live.join("players.db")).unwrap();
    toggle(&root, "Shop", false).unwrap();
    let off = folder(&root, "Shop", false);
    assert!(root_id(&off).unwrap() != previous);
    assert_eq!(fs::read(off.join("players.db")).unwrap(), b"progress");
    let hardened = root_id(&off).unwrap();
    toggle(&root, "Shop", true).unwrap();
    assert!(root_id(&live).unwrap() == hardened);
}

fn shared_install(root: &Path) -> (std::sync::Arc<crate::engine::Engine>, PathBuf) {
    let mut config = config::Config::default();
    config.servers.clear();
    config.no_save = true;
    for i in 0..12 {
        let server = config::Server {
            name: format!("Map {i}"),
            folder: root
                .join(if i == 11 { "separate" } else { "shared" })
                .to_string_lossy()
                .into_owned(),
            use_server_api: i % 2 == 0,
            ..config::Server::default()
        };
        fs::create_dir_all(server.win64().join(ACTIVE)).unwrap();
        config.servers.push(server);
    }
    let win64 = config.servers[0].win64();
    (crate::engine::Engine::new(config, false), win64)
}

#[cfg(all(windows, feature = "desktop"))]
mod before_stop {
    use super::*;
    use crate::engine::{Engine, State};
    use std::sync::Arc;

    // This running map has no console. Reaching that guard means all checks before reservation passed.
    fn check(engine: &Engine, root: &Path, api: &str, action: &Action, refuse: bool) {
        engine.config().servers[0].api_version = api.into();
        engine.live()[0].state = State::Running;
        let token = engine.live()[0].cancel.clone();
        let plan = engine.maintenance_plan(root).unwrap();
        let inv = inventory(root).unwrap();
        let before = fs::read(root.join(MANIFEST)).ok();
        let message = engine
            .maintain_plugins((0, &plan), &inv.revision, action, false, Default::default(), None)
            .err()
            .expect("must not reach the countdown");
        assert_eq!(engine.live()[0].state, State::Running);
        assert!(Arc::ptr_eq(&token, &engine.live()[0].cancel));
        assert!(engine.live().iter().all(|e| !e.plugin_maintenance));
        assert_eq!(fs::read(root.join(MANIFEST)).ok(), before);
        assert!(!root.join(JOURNAL).exists());
        if refuse {
            let _lock = lock(root).unwrap();
            let reason = apply(root, api, &inv.revision, action).unwrap_err();
            assert!(
                message.contains(&reason) && message.contains("No server was stopped"),
                "{reason} / {message}"
            );
        } else {
            assert!(message.contains("working console"), "{message}");
        }
    }

    #[test]
    fn reg_1222_f1_graph_includes_other_plugins_and_the_whole_batch() {
        let dir = paths::TestDir::new("pre-stop-graph");
        let (engine, root) = shared_install(&dir);
        plugin(&root, "Shop", "[]");
        let new = update_zip(&root, "New", r#"{"Version":1}"#, "{}");
        let install = Action::Install {
            path: new.path,
            sha256: new.sha256,
        };
        for api in ["", "1.0"] {
            check(&engine, &root, api, &install, true);
        }
        plugin(&root, "Chat", r#"["Shop"]"#);
        check(&engine, &root, "2.11", &Action::Remove { name: "Shop".into() }, true);
        let shop = update_zip(&root, "Shop", r#"{"Version":2,"Dependencies":["Chat"]}"#, "{}");
        let duplicate = Action::Install {
            path: shop.path.clone(),
            sha256: shop.sha256.clone(),
        };
        check(&engine, &root, "2.11", &duplicate, true);
        check(
            &engine,
            &root,
            "2.11",
            &Action::UpdateSelected {
                packages: vec![shop.clone()],
            },
            true,
        );
        let chat = update_zip(&root, "Chat", r#"{"Version":2}"#, "{}");
        let both = Action::UpdateSelected {
            packages: vec![shop, chat],
        };
        check(&engine, &root, "", &both, false);
        run(&root, both).unwrap();
    }

    #[test]
    fn reg_1222_f1_switch_members_and_readoption_are_checked() {
        let dir = paths::TestDir::new("pre-stop-switch");
        let (engine, root) = shared_install(&dir);
        plugin(&root, "Shop", "[]");
        plugin(&root, "Chat", r#"["Shop"]"#);
        adopt(&root, "Chat");
        let group = |names| Action::SwitchGroup {
            name: "Shop".into(),
            enabled: false,
            names,
        };
        check(&engine, &root, "2.11", &group(vec!["Shop".into()]), true);
        check(&engine, &root, "", &group(vec!["Chat".into(), "Shop".into()]), false);
        let off = |name: &str| Action::SetEnabled {
            name: name.into(),
            enabled: false,
        };
        check(&engine, &root, "2.11", &off("Shop"), true);
        check(&engine, &root, "", &off("Chat"), true);
        fs::write(
            folder(&root, "Chat", true).join("PluginInfo.json"),
            r#"{"Version":3,"Dependencies":["Gone"]}"#,
        )
        .unwrap();
        let accept = review_local_files(&root, "Chat").unwrap();
        check(&engine, &root, "2.11", &accept, true);
    }

    #[test]
    fn reg_1222_f1_settings_and_saved_proposals_are_revalidated() {
        let dir = paths::TestDir::new("pre-stop-settings");
        let (engine, root) = shared_install(&dir);
        plugin(&root, "Shop", "[]");
        let live = folder(&root, "Shop", true).join("config.json");
        let revision = sha(&fs::read(&live).unwrap());
        let save = |text: &str| Action::SaveConfig {
            name: "Shop".into(),
            file: "config.json".into(),
            text: text.into(),
            revision: revision.clone(),
        };
        check(&engine, &root, "", &save("{"), true);
        check(&engine, &root, "", &save("{}"), false);
        adopt(&root, "Shop");
        run(
            &root,
            Action::StageConfig {
                name: "Shop".into(),
                file: "config.json".into(),
                text: "{}".into(),
                revision: revision.clone(),
            },
        )
        .unwrap();
        fs::write(live, r#"{"later":1}"#).unwrap();
        check(
            &engine,
            &root,
            "2.11",
            &Action::ApplyConfig {
                name: "Shop".into(),
                file: "config.json".into(),
            },
            true,
        );
        run(
            &root,
            Action::DiscardConfig {
                name: "Shop".into(),
                file: "config.json".into(),
            },
        )
        .unwrap();
        check(&engine, &root, "2.11", &save("{}"), true);
    }

    #[test]
    fn reg_1222_f1_undo_and_go_back_use_the_previous_metadata() {
        let dir = paths::TestDir::new("pre-stop-undo");
        let (engine, root) = shared_install(&dir);
        plugin(&root, "Shop", "[]");
        let undo = Action::Rollback { name: "Shop".into() };
        let back = |compatibility_confirmed| Action::RollbackBinaries {
            name: "Shop".into(),
            compatibility_confirmed,
        };
        adopt(&root, "Shop");
        check(&engine, &root, "2.11", &back(true), true);
        let update = update_zip(&root, "Shop", r#"{"Version":2}"#, "{}");
        run(&root, Action::UpdateSelected { packages: vec![update] }).unwrap();
        check(&engine, &root, "", &undo, true);
        check(&engine, &root, "", &back(true), true);
        check(&engine, &root, "2.11", &back(false), true);
        mark_started(&root).unwrap();
        check(&engine, &root, "2.11", &undo, true);
        check(&engine, &root, "2.11", &back(true), false);
        assert!(run(&root, back(true)).unwrap().contains("Went back to Shop"));
    }

    #[test]
    fn reg_1222_f1_an_install_checks_the_data_it_would_keep() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = paths::TestDir::new("pre-stop-kept");
        let (engine, root) = shared_install(&dir);
        plugin(&root, "Shop", "[]");
        let shop = folder(&root, "Shop", true);
        let older = Action::UpdateSelected {
            packages: vec![update_zip(&root, "Shop", r#"{"Version":1}"#, "{}")],
        };
        fs::create_dir(shop.join("data")).unwrap();
        let db = shop.join("data/players.db");
        fs::write(&db, b"SQLite format 3\0 and more").unwrap();
        check(&engine, &root, "", &older, true);
        // Nobody can tell what an unreadable file holds until the server has stopped.
        let held = File::options().read(true).share_mode(0).open(&db).unwrap();
        check(&engine, &root, "", &older, false);
        drop(held);
        fs::write(&db, b"Not a database at all").unwrap();
        check(&engine, &root, "", &older, false);
        run(&root, older).unwrap();
        // A removed plugin comes back with the data in its backup.
        fs::write(&db, b"SQLite format 3\0 and more").unwrap();
        run(&root, Action::Remove { name: "Shop".into() }).unwrap();
        let zip = update_zip(&root, "Shop", r#"{"Version":0.5}"#, "{}");
        let install = Action::Install {
            path: zip.path,
            sha256: zip.sha256,
        };
        check(&engine, &root, "", &install, true);

        // Versions whose settings the Hub knows are checked against the settings that stay.
        plugin(&root, "Permissions", "[]");
        let file = folder(&root, "Permissions", true).join("config.json");
        let info = r#"{"FullName":"Ark:SA Permissions","Version":1.2}"#;
        let mut update = update_zip(&root, "Permissions", info, "{}");
        let action = |update: &Update| Action::UpdateSelected {
            packages: vec![update.clone()],
        };
        fs::write(&file, r#"{"Mysql":{"MysqlPort":"private"},}"#).unwrap();
        check(&engine, &root, "", &action(&update), true);
        let held = File::options().read(true).share_mode(0).open(&file).unwrap();
        check(&engine, &root, "", &action(&update), false);
        drop(held);
        fs::write(&file, "{}").unwrap();
        check(&engine, &root, "", &action(&update), false);
        let choice = MergeChoice {
            revision: sha(b"older settings"),
            result: String::new(),
        };
        update.merges.insert("config.json".into(), choice);
        check(&engine, &root, "", &action(&update), true);
    }

    #[test]
    fn reg_1222_f1_files_changed_outside_the_hub_are_found_early() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = paths::TestDir::new("pre-stop-owned");
        let (engine, root) = shared_install(&dir);
        plugin(&root, "Shop", "[]");
        let symbols = folder(&root, "Shop", true).join("Shop.pdb");
        fs::write(&symbols, b"symbols").unwrap();
        adopt(&root, "Shop");
        let off = Action::SetEnabled {
            name: "Shop".into(),
            enabled: false,
        };
        let remove = Action::Remove { name: "Shop".into() };
        check(&engine, &root, "", &off, false);
        fs::write(&symbols, b"changed").unwrap();
        for action in [&off, &remove] {
            check(&engine, &root, "", action, true);
        }
        let held = File::options().read(true).share_mode(0).open(&symbols).unwrap();
        for action in [&off, &remove] {
            check(&engine, &root, "", action, false);
        }
        drop(held);
        fs::remove_file(&symbols).unwrap();
        for action in [&off, &remove] {
            check(&engine, &root, "", action, true);
        }
    }

    #[test]
    fn reg_1222_f1_first_change_ignores_live_data_until_shutdown() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = paths::TestDir::new("pre-stop-live");
        let (engine, root) = shared_install(&dir);
        plugin(&root, "Shop", "[]");
        let shop = folder(&root, "Shop", true);
        let wal = shop.join("players.db-wal");
        fs::write(&wal, b"pending").unwrap();
        let held = File::options()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .open(shop.join("players.db"))
            .unwrap();
        let off = Action::SetEnabled {
            name: "Shop".into(),
            enabled: false,
        };
        check(&engine, &root, "", &off, false);
        assert!(!root.join(STORE).exists());
        fs::remove_file(&wal).unwrap();
        check(&engine, &root, "", &off, false);
        drop(held);
        let file = shop.join("config.json");
        let save = Action::SaveConfig {
            name: "Shop".into(),
            file: "config.json".into(),
            text: "{}".into(),
            revision: sha(&fs::read(&file).unwrap()),
        };
        let held = File::options().read(true).share_mode(0).open(&file).unwrap();
        check(&engine, &root, "", &save, false);
        drop(held);
        run(&root, save).unwrap();
        let undo = Action::Rollback { name: "Shop".into() };
        let held = File::options().read(true).share_mode(0).open(&file).unwrap();
        check(&engine, &root, "2.11", &undo, false);
        // Only the settings revision has to wait. The graph can still be checked.
        let inv = inventory(&root).unwrap();
        let reason = check_before_stop(&root, "", &inv, &undo, &[]).unwrap_err();
        drop(held);
        assert_eq!(reason, apply(&root, "", &inv.revision, &undo).unwrap_err());
        fs::write(&file, r#"{"changed":1}"#).unwrap();
        check(&engine, &root, "", &undo, true);
        run(&root, off).unwrap();
        assert!(!inventory(&root).unwrap().plugins[0].enabled);
    }
}

#[test]
fn eleven_sibling_profiles_share_one_plugin_state_and_lock_including_api_off() {
    let root = paths::TestDir::new("hub-plugin-shared");
    let (engine, win64) = shared_install(&root);
    let profiles = engine.plugin_profiles(&win64).unwrap();
    assert_eq!(profiles, (0..11).map(|i| format!("Map {i}")).collect::<Vec<_>>());
    plugin(&win64, "Shop", "[]");
    adopt(&win64, "Shop");
    toggle(&win64, "Shop", false).unwrap();
    let _lock = lock(&win64).unwrap();
    for i in 0..11 {
        let sibling = engine.server(i).unwrap().win64();
        assert!(lock(&sibling).is_err());
        let inv = inventory(&sibling).unwrap();
        assert_eq!(inv.plugins.len(), 1);
        assert!(inv.plugins[0].managed && !inv.plugins[0].enabled);
    }
    let separate = engine.server(11).unwrap().win64();
    let _separate = lock(&separate).unwrap();
    assert!(inventory(&separate).unwrap().plugins.is_empty());
}

#[test]
fn an_interrupted_first_change_leaves_a_plugin_untouched_or_fully_changed() {
    for step in 1..=5 {
        let root = fixture();
        plugin(&root, "Shop", "[]");
        transaction::INTERRUPT.set(step);
        let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| toggle(&root, "Shop", false))).is_err();
        transaction::INTERRUPT.set(0);
        {
            let _lock = lock(&root).unwrap();
            recover(&root).unwrap();
        }
        let p = &inventory(&root).unwrap().plugins[0];
        assert!(p.warnings.is_empty(), "step {step}: {:?}", p.warnings);
        assert_eq!(p.managed, !p.enabled, "step {step}");
        assert!(stopped || p.managed, "step {step}");
        assert!(folder(&root, "Shop", p.enabled).join("Shop.dll").exists());
    }
}

/// Plugins copied in by hand need no separate step: the first confirmed change records them, and looking never does.
#[cfg(windows)]
#[test]
fn the_first_change_starts_tracking_plugins_installed_by_hand() {
    let temp = fixture();
    let (engine, root) = shared_install(&temp);
    engine.config().servers.iter_mut().for_each(|s| s.api_version = "2.11".into());
    plugin(&root, "Core", "[]");
    plugin(&root, "Shop", r#"["Core"]"#);
    plugin(&root, "Other", "[]");
    let tracked = || {
        let known = inventory(&root).unwrap();
        known.plugins.into_iter().filter(|p| p.managed).map(|p| p.name).collect::<Vec<_>>()
    };
    let commit = |action: &Action| engine.commit_plugin(0, &root, &inventory(&root).unwrap().revision, action);
    let live = folder(&root, "Shop", true).join("config.json");
    let revision = || read_config(&root, "Shop", "config.json").unwrap().revision;
    let later = Action::StageConfig {
        name: "Shop".into(),
        file: "config.json".into(),
        text: r#"{"key":"later"}"#.into(),
        revision: revision(),
    };
    assert!(commit(&later).is_err());
    assert!(tracked().is_empty());

    // A review that no longer matches the disk records nothing and changes nothing.
    let stale = inventory(&root).unwrap().revision;
    let edit = Action::SaveConfig {
        name: "Shop".into(),
        file: "config.json".into(),
        text: r#"{"key":"new"}"#.into(),
        revision: revision(),
    };
    fs::write(folder(&root, "Other", true).join("PluginInfo.json"), r#"{"Version":9.00}"#).unwrap();
    assert!(engine.commit_plugin(0, &root, &stale, &edit).is_err());
    assert!(tracked().is_empty());
    assert_eq!(fs::read(&live).unwrap(), br#"{"key":"local"}"#);

    // A package that fails its check takes the tracking of every plugin in the change down with it.
    let bad = Action::UpdateSelected {
        packages: vec![Update {
            name: "Shop".into(),
            path: package(&root, &[]),
            sha256: "0".repeat(64),
            merges: BTreeMap::new(),
        }],
    };
    assert!(commit(&bad).is_err());
    assert!(tracked().is_empty() && !root.join(MANIFEST).exists());

    commit(&edit).unwrap();
    assert_eq!(fs::read(&live).unwrap(), br#"{"key":"new"}"#);
    assert_eq!(tracked(), ["Shop"]);
    assert!(root.join(STORE).join("managed").exists());
    commit(&Action::Rollback { name: "Shop".into() }).unwrap();
    assert_eq!(fs::read(&live).unwrap(), br#"{"key":"local"}"#);

    let off = Action::SwitchGroup {
        name: "Core".into(),
        names: vec!["Core".into(), "Shop".into()],
        enabled: false,
    };
    commit(&off).unwrap();
    assert_eq!(tracked(), ["Core", "Shop"]);
    assert!(!folder(&root, "Core", true).exists() && !folder(&root, "Shop", true).exists());

    // Removing an untracked plugin keeps a copy to restore, as it does for any other.
    commit(&Action::Remove { name: "Other".into() }).unwrap();
    assert!(!folder(&root, "Other", true).exists());
    commit(&Action::Rollback { name: "Other".into() }).unwrap();
    assert!([true, false]
        .iter()
        .any(|on| folder(&root, "Other", *on).join("Other.dll").exists()));
}

#[test]
fn launch_checks_active_dll_and_metadata_drift_but_allows_runtime_data() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    adopt(&root, "Shop");
    let active = folder(&root, "Shop", true);
    fs::write(active.join("data.db"), b"new player progress").unwrap();
    fs::write(active.join("config.json"), br#"{"key":"changed"}"#).unwrap();
    mark_started(&root).unwrap();
    for leaf in ["Shop.dll", "PluginInfo.json"] {
        let path = active.join(leaf);
        let previous = fs::read(&path).unwrap();
        let mut changed = previous.clone();
        changed[4] ^= 1;
        fs::write(&path, changed).unwrap();
        assert!(mark_started(&root).is_err(), "{leaf} drift reached launch");
        fs::write(&path, previous).unwrap();
        mark_started(&root).unwrap();
    }
    fs::rename(&active, root.join("manual-backup")).unwrap();
    assert!(mark_started(&root).is_err());
}

#[test]
fn a_disabled_binary_cannot_be_reactivated_after_external_drift() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    adopt(&root, "Shop");
    toggle(&root, "Shop", false).unwrap();
    let disabled = folder(&root, "Shop", false);
    let mut changed = dll();
    changed.push(42);
    fs::write(disabled.join("Shop.dll"), &changed).unwrap();
    // The inactive folder is outside the loader. It cannot affect this start.
    mark_started(&root).unwrap();
    assert!(toggle(&root, "Shop", true).is_err());
    assert!(!folder(&root, "Shop", true).exists());
    assert_eq!(fs::read(disabled.join("Shop.dll")).unwrap(), changed);
    fs::rename(&disabled, root.join("misplaced")).unwrap();
    assert!(mark_started(&root).is_err());
}

#[test]
fn launch_rejects_unmanaged_folder_alias_to_disabled_store() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    adopt(&root, "Shop");
    toggle(&root, "Shop", false).unwrap();
    // Rebuild with native separators so mklink doesn't parse the slashes in ACTIVE
    // and DISABLED as command switches.
    let disabled: PathBuf = folder(&root, "Shop", false).components().collect();
    let link: PathBuf = folder(&root, "Alias", true).components().collect();
    #[cfg(windows)]
    assert!(paths::junction(&link, &disabled));
    #[cfg(unix)]
    std::os::unix::fs::symlink(&disabled, &link).unwrap();
    assert!(mark_started(&root).unwrap_err().contains("link or junction"));
    #[cfg(windows)]
    fs::remove_dir(&link).unwrap();
    #[cfg(unix)]
    fs::remove_file(&link).unwrap();
    mark_started(&root).unwrap();
    assert_eq!(fs::read(disabled.join("Shop.dll")).unwrap(), dll());
}

#[test]
fn launch_rejects_linked_unmanaged_loader_candidates_without_blocking_independent_plugins() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    adopt(&root, "Shop");
    toggle(&root, "Shop", false).unwrap();
    let source = folder(&root, "Shop", false).join("Shop.dll");
    plugin(&root, "Overlay", "[]");
    let overlay = folder(&root, "Overlay", true);
    mark_started(&root).unwrap();
    for leaf in ["Overlay.dll.ArkApi", "Overlay.dll"] {
        let path = overlay.join(leaf);
        if path.exists() {
            fs::remove_file(&path).unwrap();
        }
        fs::hard_link(&source, &path).unwrap();
        assert!(mark_started(&root).unwrap_err().contains("Remove the alias"));
        fs::remove_file(path).unwrap();
    }
    fs::write(overlay.join("Overlay.dll"), dll()).unwrap();
    mark_started(&root).unwrap();
}

/// Offline filesystem smoke measurement, deliberately outside the normal suite.
/// The fixture writer warms OS caches. No renderer, live servers or cache flush.
#[test]
#[ignore = "opt-in local performance measurement, use --ignored --nocapture"]
fn benchmark_inventory_200_plugins_11_profiles() {
    use std::time::Instant;
    let root = paths::TestDir::new("hub-plugin-benchmark");
    let (engine, win64) = shared_install(&root);
    private::create(&win64.join(STORE)).unwrap();
    fs::create_dir(win64.join(DISABLED)).unwrap();
    let mut state = manifest(&win64).unwrap();
    for i in 0..200 {
        let name = format!("Fixture{i:03}");
        plugin(&win64, &name, "[]");
        let active = folder(&win64, &name, true);
        let enabled = i % 4 != 0;
        let mut owned = BTreeMap::new();
        for leaf in [format!("{name}.dll"), "PluginInfo.json".to_owned()] {
            let bytes = fs::read(active.join(&leaf)).unwrap();
            owned.insert(leaf, sha(&bytes));
        }
        if !enabled {
            paths::rename_new(&active, &folder(&win64, &name, false)).unwrap();
        }
        state.managed.insert(
            name,
            Record {
                defaults: None,
                package_hash: None,
                version: "1.20".into(),
                enabled,
                removed: false,
                owned,
                backup: None,
                previous_package: None,
                staged: BTreeMap::new(),
            },
        );
    }
    publish(&win64, &state).unwrap();
    let mut elapsed = Vec::with_capacity(20);
    for _ in 0..20 {
        let start = Instant::now();
        let profiles = engine.plugin_profiles(&win64).unwrap();
        let inv = inventory(&win64).unwrap();
        elapsed.push(start.elapsed().as_secs_f64() * 1000.);
        assert_eq!(profiles.len(), 11);
        assert!(inv.warnings.is_empty());
        assert_eq!(inv.plugins.len(), 200);
        assert_eq!(inv.plugins.iter().filter(|p| p.enabled).count(), 150);
        assert!(inv
            .plugins
            .iter()
            .all(|p| p.managed && p.warnings.is_empty() && p.configs == ["config.json"]));
    }
    let first = elapsed[0];
    elapsed.sort_by(f64::total_cmp);
    println!("Offline inventory ({}; 150 active, 50 disabled, 11 shared profiles; 20 uncached Hub scans, OS caches warm): first={first:.2}ms p50={:.2}ms p95={:.2}ms max={:.2}ms",if cfg!(debug_assertions){"debug"}else{"release"},elapsed[9],elapsed[18],elapsed[19]);
}

#[test]
fn validation_and_crash_recovery_errors_guide_repairs_without_disclosing_values() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    adopt(&root, "Shop");
    let secret = "never-echo-this";
    let current = read_config(&root, "Shop", "config.json").unwrap();
    let bad = run(
        &root,
        Action::SaveConfig {
            name: "Shop".into(),
            file: "config.json".into(),
            text: format!(r#"{{"{secret}":"{secret}",}}"#),
            revision: current.revision,
        },
    )
    .unwrap_err();
    assert!(bad.contains("line") && !bad.contains(secret));
    fs::write(root.join(JOURNAL), secret).unwrap();
    let error = recover(&root).unwrap_err();
    assert!(error.contains("intent.json") && error.contains("stopped") && !error.contains(secret));
    assert_eq!(fs::read_to_string(root.join(JOURNAL)).unwrap(), secret);
}

#[test]
fn pending_database_writes_and_secrets_are_not_copied_into_diagnostics() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    let path = folder(&root, "Shop", true).join("shop.db-wal");
    fs::write(&path, b"pending changes").unwrap();
    let error = run(&root, Action::Remove { name: "Shop".into() }).unwrap_err();
    assert!(error.contains("checkpoint"));
    assert_eq!(fs::read(path).unwrap(), b"pending changes");
    let secret = "private-token";
    let config = Config {
        schema: None,
        text: secret.into(),
        revision: "old".into(),
    };
    let action = Action::StageConfig {
        name: "Shop".into(),
        file: "config.json".into(),
        text: secret.into(),
        revision: "old".into(),
    };
    assert!(!format!("{config:?} {action:?}").contains(secret));
}

#[test]
fn publisher_metadata_obeys_loader_defaults_types_and_decimal_comparisons() {
    let mut p = Plugin {
        name: "Permissions".into(),
        enabled: true,
        ..Plugin::default()
    };
    metadata::parse(
        br#"{"FullName":"Permissions","Version":1.2,"MinApiVersion":1.19,"PreventUnloading":true}"#,
        &mut p,
    )
    .unwrap();
    assert!(p.prevent_unloading);
    let mut shop = Plugin {
        name: "ArkShop".into(),
        enabled: true,
        ..Plugin::default()
    };
    metadata::parse(
        br#"{"Version":1.82,"MinApiVersion":1.19,"Dependencies":["Permissions"]}"#,
        &mut shop,
    )
    .unwrap();
    assert!(metadata::graph(std::slice::from_ref(&shop), "2.11").is_err());
    metadata::graph(&[p, shop], "2.11").unwrap();
    let mut other = Plugin {
        name: "Other".into(),
        enabled: true,
        ..Plugin::default()
    };
    assert!(metadata::parse(br#"{"MinApiVersion":0.00}"#, &mut other)
        .unwrap_err()
        .contains("No published Version"));
    assert!(other.version.is_empty());
    metadata::parse(br#"{"Version":1.07,"MinApiVersion":0.00}"#, &mut other).unwrap();
    metadata::graph(std::slice::from_ref(&other), "").unwrap();
    metadata::parse(br#"{"Version":1.07,"MinApiVersion":2.110000001}"#, &mut other).unwrap();
    metadata::graph(&[other], "2.11").unwrap();
    for invalid in [
        r#"{"PreventUnloading":"false"}"#,
        r#"{"Description":7}"#,
        r#"{"Version":1e99}"#,
        "[]",
    ] {
        assert!(metadata::parse(invalid.as_bytes(), &mut Plugin::default()).is_err());
    }
}

#[test]
fn crash_marker_is_advisory_and_survives_disable_and_repair() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    let dir = folder(&root, "Shop", true);
    let marker = br#"{"SymbolKind":"offset","Symbol":"Example","DllHash":"old"}"#;
    fs::write(dir.join("OffsetCrash.json"), marker).unwrap();
    fs::write(dir.join("Admin.json"), b"{}").unwrap();
    fs::write(root.join("config.json"), br#"{"settings":{"EssentialPlugins":{}}}"#).unwrap();
    let p = inventory(&root).unwrap().plugins.remove(0);
    assert!(p.crash_marker && p.warnings.is_empty());
    assert_eq!(p.configs, ["config.json", "Admin.json"]);
    assert!(read_config(&root, "Shop", "OffsetCrash.json").is_err());
    adopt(&root, "Shop");
    toggle(&root, "Shop", false).unwrap();
    let path = package(&root, &[]);
    let sha256 = inspect_zip(&path).unwrap().sha256;
    run(&root, Action::Install { path, sha256 }).unwrap();
    assert_eq!(fs::read(folder(&root, "Shop", false).join("OffsetCrash.json")).unwrap(), marker);
}

#[test]
fn loader_stem_aliases_are_visible_but_cannot_be_adopted_or_packaged() {
    let root = fixture();
    plugin(&root, "Shop.old", "[]");
    let inv = inventory(&root).unwrap();
    assert_eq!(inv.plugins[0].name, "Shop.old");
    assert!(inv.plugins[0].warnings[0].contains("a dot in its name"));
    assert!(run(&root, Action::Remove { name: "Shop.old".into() }).is_err());
    for name in [
        "Shop.old/Shop.old.dll",
        "Unknown/Shop/Shop.dll",
        "ArkApi/Plugins/Other/Shop.dll",
        "Shop.old.dll",
    ] {
        assert!(archive::dll_layout(name).is_err());
    }
}

#[test]
fn server_relative_archive_installs_only_the_plugin_and_previews_root_defaults() {
    let root = fixture();
    let path = root.join("relative.zip");
    let prefix = "ShooterGame/Binaries/Win64/ArkApi/Plugins/Shop/";
    let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let mut writer = zip::ZipWriter::new(File::create(&path).unwrap());
    writer.add_directory("ShooterGame/", opts).unwrap();
    writer.add_directory(prefix, opts).unwrap();
    let data = dll();
    let files: [(&str, &[u8]); 4] = [
        ("Shop.dll", &data),
        ("PluginInfo.json", br#"{"Version":2.10}"#),
        ("config.json", br#"{"root":true}"#),
        ("Examples/config.json", br#"{"example":true}"#),
    ];
    for (leaf, bytes) in files {
        writer.start_file(format!("{prefix}{leaf}"), opts).unwrap();
        writer.write_all(bytes).unwrap();
    }
    writer.finish().unwrap();
    let pkg = inspect_zip(&path).unwrap();
    assert_eq!(pkg.name, "Shop");
    assert_eq!(
        read_zip_defaults(&path, &pkg.sha256, "config.json").unwrap().text,
        r#"{"root":true}"#
    );
    run(&root, Action::Install { path, sha256: pkg.sha256 }).unwrap();
    let dir = folder(&root, "Shop", true);
    assert!(dir.join("Shop.dll").is_file() && dir.join("Examples/config.json").is_file());
    assert!(!dir.join("ShooterGame").exists());
}

#[test]
fn loader_dependencies_match_exact_spelling_and_pending_binaries_block_start() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    plugin(&root, "Mail", r#"["shop"]"#);
    let inv = inventory(&root).unwrap();
    assert!(metadata::graph(&inv.plugins, "2.11").is_err());
    adopt(&root, "Shop");
    let waiting = folder(&root, "Shop", true).join("Shop.dll.ArkApi");
    fs::write(&waiting, [dll(), vec![1]].concat()).unwrap();
    assert!(mark_started(&root).is_err());
    // The copy a publisher's ZIP leaves behind changes nothing when ArkAPI swaps it in.
    fs::write(&waiting, dll()).unwrap();
    mark_started(&root).unwrap();
}

#[test]
fn rejects_damaged_crc_wrong_architecture_and_oversized_directory() {
    let root = fixture();
    let path = package(&root, &[]);
    let mut original = fs::read(&path).unwrap();
    let index = original.windows(2).position(|x| x == b"MZ").unwrap();
    original[index + 17] ^= 1;
    fs::write(&path, &original).unwrap();
    assert!(inspect_zip(&path).is_err());
    let end = original.windows(4).rposition(|x| x == b"PK\x05\x06").unwrap();
    original[end + 8..end + 12].copy_from_slice(&[1, 16, 1, 16]);
    fs::write(&path, &original).unwrap();
    assert!(inspect_zip(&path).unwrap_err().contains("4,096"));
    let mut x86 = dll();
    x86[68] = 0x4c;
    x86[69] = 0x01;
    assert!(metadata::check_pe(&mut io::Cursor::new(x86)).is_err());
}
#[test]
fn config_and_metadata_size_limits_are_inclusive() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    let dir = folder(&root, "Shop", true);
    let file = dir.join("custom.ini");
    let bytes = vec![b'x'; MAX_CONFIG as usize];
    fs::write(&file, &bytes).unwrap();
    assert_eq!(read_config(&root, "Shop", "custom.ini").unwrap().text.len() as u64, MAX_CONFIG);
    fs::OpenOptions::new().append(true).open(&file).unwrap().write_all(b"x").unwrap();
    assert!(read_config(&root, "Shop", "custom.ini").is_err());
    let path = dir.join("PluginInfo.json");
    let mut bytes = fs::read(&path).unwrap();
    bytes.resize(MAX_META as usize, b' ');
    fs::write(&path, &bytes).unwrap();
    assert!(inventory(&root).unwrap().plugins[0].warnings.is_empty());
    bytes.push(b' ');
    fs::write(&path, &bytes).unwrap();
    assert!(!inventory(&root).unwrap().plugins[0].warnings.is_empty());
}

#[test]
fn immutable_defaults_are_separate_from_local_edits_and_verified() {
    let root = fixture();
    let path = package(&root, &[]);
    let sha256 = inspect_zip(&path).unwrap().sha256;
    let preview = read_zip_defaults(&path, &sha256, "config.json").unwrap();
    run(&root, Action::Install { path, sha256 }).unwrap();
    let current = read_config(&root, "Shop", "config.json").unwrap();
    run(
        &root,
        Action::SaveConfig {
            name: "Shop".into(),
            file: "config.json".into(),
            text: "{}".into(),
            revision: current.revision,
        },
    )
    .unwrap();
    assert_eq!(read_defaults(&root, "Shop", "config.json").unwrap().text, preview.text);
    assert_ne!(read_config(&root, "Shop", "config.json").unwrap().text, preview.text);
    let m = manifest(&root).unwrap();
    let defaults = m.managed["Shop"].defaults.as_ref().unwrap();
    let file = transaction::stage(&root, &defaults.id).unwrap().join("defaults/config.json");
    fs::write(file, b"changed").unwrap();
    assert!(read_defaults(&root, "Shop", "config.json").is_err());
}

#[test]
fn switches_entire_reviewed_dependency_set_or_recovers_every_member() {
    let root = fixture();
    for (name, deps) in [("Shop", "[]"), ("Mail", r#"["Shop"]"#), ("Gift", r#"["Mail"]"#)] {
        plugin(&root, name, deps);
        adopt(&root, name);
    }
    let names = switch_group(&inventory(&root).unwrap(), "Shop", false).unwrap();
    assert_eq!(names, ["Gift", "Mail", "Shop"]);
    let disable = Action::SwitchGroup {
        name: "Shop".into(),
        names: names.clone(),
        enabled: false,
    };
    let partial = Action::SwitchGroup {
        name: "Shop".into(),
        names: vec!["Shop".into()],
        enabled: false,
    };
    assert!(run(&root, partial).is_err());
    for step in [3, 4] {
        transaction::INTERRUPT.with(|p| p.set(step));
        assert!(std::panic::catch_unwind(|| run(&root, disable.clone())).is_err());
        recover(&root).unwrap();
        assert!(inventory(&root).unwrap().plugins.iter().all(|p| p.enabled && p.warnings.is_empty()));
    }
    run(&root, disable).unwrap();
    let inv = inventory(&root).unwrap();
    assert!(inv.plugins.iter().all(|p| !p.enabled));
    assert_eq!(switch_group(&inv, "Gift", true).unwrap(), names);
    run(
        &root,
        Action::SwitchGroup {
            name: "Gift".into(),
            names,
            enabled: true,
        },
    )
    .unwrap();
    assert!(inventory(&root).unwrap().plugins.iter().all(|p| p.enabled));
}

#[test]
fn developer_import_library_is_validated_but_never_installed() {
    let root = fixture();
    for invalid in [
        "Shop/Shop.lib",
        "Shop/ONLY FOR DEVELOPERS/Other.lib",
        "Shop/ONLY FOR DEVELOPERS/Shop.exe",
    ] {
        assert!(inspect_zip(&package(&root, &[(invalid, b"unexpected")])).is_err());
    }
    let path = package(&root, &[("Shop/ONLY FOR DEVELOPERS/Shop.lib", b"!<arch>\n")]);
    let pkg = inspect_zip(&path).unwrap();
    assert!(!pkg.files.iter().any(|name| name.ends_with(".lib")));
    run(&root, Action::Install { path, sha256: pkg.sha256 }).unwrap();
    assert!(!folder(&root, "Shop", true).join("ONLY FOR DEVELOPERS").exists());
}

/// Real ZIPs carry a `.dll.arkapi` copy of the DLL beside it, in any letter case.
#[test]
fn a_reload_copy_of_the_dll_is_checked_but_never_installed() {
    let root = fixture();
    let path = package(&root, &[("Shop/Shop.dll.arkapi", b"different")]);
    assert!(inspect_zip(&path).unwrap_err().contains("isn't a copy of Shop.dll"));
    let path = package(&root, &[("Shop/Other.dll.arkapi", &dll())]);
    assert!(inspect_zip(&path).is_err());
    let path = package(&root, &[("Shop/Shop.dll.arkapi", &dll())]);
    let pkg = inspect_zip(&path).unwrap();
    assert!(!pkg.files.iter().any(|name| name.ends_with(".arkapi")));
    run(&root, Action::Install { path, sha256: pkg.sha256 }).unwrap();
    let copy = folder(&root, "Shop", true).join("Shop.dll.ArkApi");
    assert!(!copy.exists());
    check_start(&root).unwrap();

    // One a hand install left there goes with the DLL it was a copy of, or ArkAPI would bring the old version back.
    fs::write(&copy, dll()).unwrap();
    let new = [dll(), b"new".to_vec()].concat();
    let path = package_with(&root, &new, &[("Shop/Shop.dll.arkapi", &new)]);
    let sha256 = inspect_zip(&path).unwrap().sha256;
    run(&root, Action::Install { path, sha256 }).unwrap();
    assert!(!copy.exists());
    assert_eq!(fs::read(copy.with_file_name("Shop.dll")).unwrap(), new);
}

#[cfg(windows)]
#[test]
fn reg_1222_u1_beta4_store() {
    use serde_json::json;
    let root = fixture();
    let store = root.join(STORE);
    private::create(&store).unwrap();
    fs::write(store.join("managed"), b"1").unwrap();
    let install = root_id(&root).unwrap();
    let edit = "0123456789abcdef";
    let removed = "fedcba9876543210";
    for id in [edit, removed] {
        fs::create_dir(store.join(id)).unwrap();
    }
    // Write the published fields directly so a change to the current writer cannot mask an incompatible reader.
    let record = |name: &str| {
        plugin(&root, name, "[]");
        let dir = folder(&root, name, true);
        json!({
            "version": "1.20", "enabled": true, "removed": false,
            "defaults": null, "package_hash": null, "backup": null, "previous_package": null, "staged": {},
            "owned": {
                (format!("{name}.dll")): sha(&dll()),
                "PluginInfo.json": sha(&fs::read(dir.join("PluginInfo.json")).unwrap())
            }
        })
    };
    let local = br#"{"key":"local"}"#;
    let mut shop = record("Shop");
    fs::write(store.join(edit).join("snapshot"), b"{}").unwrap();
    shop["backup"] = json!({
        "settings_file": "config.json", "id": edit, "version": "1.20", "enabled": true, "used": false,
        "defaults": null, "package_hash": null, "owned": {}, "hash": sha(b"{}"), "after": sha(local)
    });
    let mut gone = record("Gone");
    let snapshot = store.join(removed).join("snapshot");
    fs::rename(folder(&root, "Gone", true), &snapshot).unwrap();
    let tree = transaction::tree(&snapshot, None).unwrap();
    gone["removed"] = json!(true);
    gone["backup"] = json!({
        "id": removed, "version": "1.20", "enabled": true, "used": false,
        "defaults": null, "package_hash": null, "owned": gone["owned"], "hash": sha(&encode(&tree).unwrap()), "after": ""
    });
    let mut later = record("Later");
    let proposal = json!({
        "install": install, "name": "Later", "file": "config.json", "version": "1.20",
        "config": {"text": r#"{"saved":true}"#, "revision": sha(local)}
    });
    later["staged"]["config.json"] = json!(crate::secure::seal_at(Some("Later"), "plugin_settings", &proposal.to_string()).unwrap());
    let data = json!({
        "schema": 1, "install": install, "history": ["Adopted Shop"], "receipts": [],
        "managed": {"Shop": shop, "Gone": gone, "Later": later}
    });
    fs::write(root.join(MANIFEST), data.to_string()).unwrap();
    let inv = inventory(&root).unwrap();
    assert_eq!(inv.history, ["Adopted Shop"]);
    assert_eq!(inv.plugins.len(), 3);
    assert!(inv.plugins.iter().all(|p| p.managed && p.warnings.is_empty()));
    assert!(inv.plugins[0].removed && inv.plugins[0].can_rollback);
    assert_eq!(inv.plugins[1].staged, ["config.json"]);
    assert!(inv.plugins[2].can_rollback);
    run(
        &root,
        Action::ApplyConfig {
            name: "Later".into(),
            file: "config.json".into(),
        },
    )
    .unwrap();
    run(&root, Action::Rollback { name: "Shop".into() }).unwrap();
    run(&root, Action::Rollback { name: "Gone".into() }).unwrap();
    assert_eq!(read_config(&root, "Later", "config.json").unwrap().text, r#"{"saved":true}"#);
    assert_eq!(read_config(&root, "Shop", "config.json").unwrap().text, "{}");
    assert_eq!(transaction::tree(&folder(&root, "Gone", true), None).unwrap(), tree);
    assert_eq!(check_start(&root).unwrap().len(), 3);
    assert_eq!(fs::read(store.join("managed")).unwrap(), b"1");
}

#[test]
fn reg_1222_u1_first_changes_keep_beta4_fields() {
    for save in [true, false] {
        let root = fixture();
        plugin(&root, "Shop", "[]");
        let original = br#"{"key":"local"}"#;
        if save {
            run(
                &root,
                Action::SaveConfig {
                    name: "Shop".into(),
                    file: "config.json".into(),
                    text: "{}".into(),
                    revision: sha(original),
                },
            )
            .unwrap();
        } else {
            toggle(&root, "Shop", false).unwrap();
        }
        let data: serde_json::Value = serde_json::from_slice(&fs::read(root.join(MANIFEST)).unwrap()).unwrap();
        assert_eq!(data["schema"], 1);
        assert_eq!(data["install"], serde_json::json!(root_id(&root).unwrap()));
        assert_eq!(fs::read(root.join(STORE).join("managed")).unwrap(), b"1");
        let shop = &data["managed"]["Shop"];
        assert_eq!(shop["version"], "1.20");
        assert_eq!(shop["enabled"], save);
        assert_eq!(shop["removed"], false);
        assert_eq!(shop["staged"], serde_json::json!({}));
        assert_eq!(shop["owned"]["Shop.dll"], sha(&dll()));
        let info = folder(&root, "Shop", save).join("PluginInfo.json");
        assert_eq!(shop["owned"]["PluginInfo.json"], sha(&fs::read(info).unwrap()));
        let backup = &shop["backup"];
        if save {
            assert_eq!(backup["settings_file"], "config.json");
            assert_eq!(backup["hash"], sha(original));
            assert_eq!(backup["after"], sha(b"{}"));
            assert_eq!(backup["used"], false);
            let id = backup["id"].as_str().unwrap();
            assert_eq!(fs::read(root.join(STORE).join(id).join("snapshot")).unwrap(), original);
        } else {
            assert!(backup.is_null());
        }
    }
}

#[test]
fn reg_1222_a2_legacy_settings_recover_and_undo() {
    for step in [3, 5] {
        let root = fixture();
        plugin(&root, "Shop", "[]");
        let dir = folder(&root, "Shop", true);
        fs::write(dir.join("Commented.json"), b"{}").unwrap();
        fs::write(dir.join("Uncommented.ini"), b"a=b").unwrap();
        adopt(&root, "Shop");
        let action = Action::SaveConfig {
            name: "Shop".into(),
            file: "Commented.json".into(),
            revision: sha(b"{}"),
            text: r#"{"a":1}"#.into(),
        };
        transaction::INTERRUPT.with(|p| p.set(step));
        assert!(std::panic::catch_unwind(|| run(&root, action)).is_err());
        recover(&root).unwrap();
        if step == 5 {
            assert_eq!(fs::read(dir.join("Commented.json")).unwrap(), br#"{"a":1}"#);
            run(&root, Action::Rollback { name: "Shop".into() }).unwrap();
        }
        assert_eq!(fs::read(dir.join("Commented.json")).unwrap(), b"{}");
        assert_eq!(inventory(&root).unwrap().plugins[0].configs, ["config.json", "Uncommented.ini"]);
    }
}

#[cfg(windows)]
#[test]
fn reg_1222_f4_locked_journal_gives_an_action_without_a_system_error() {
    use std::os::windows::fs::OpenOptionsExt;
    let root = fixture();
    plugin(&root, "Shop", "[]");
    adopt(&root, "Shop");
    transaction::INTERRUPT.with(|p| p.set(13));
    let done = toggle(&root, "Shop", false).unwrap();
    assert!(done.contains("tidying up") && !done.contains(".hub-plugins"), "{done}");
    let held = File::options().read(true).share_mode(0).open(root.join(JOURNAL)).unwrap();
    let error = recover(&root).unwrap_err();
    assert!(
        error.contains("another program") && !error.contains("os error") && !error.contains(".hub-plugins"),
        "{error}"
    );
    drop(held);
    recover(&root).unwrap();
}

#[test]
fn reg_1222_a4_committed_with_cleanup_pending() {
    for switch in [false, true] {
        let root = fixture();
        plugin(&root, "Shop", "[]");
        adopt(&root, "Shop");
        transaction::INTERRUPT.with(|p| p.set(13));
        let result = if switch {
            toggle(&root, "Shop", false)
        } else {
            run(&root, Action::Remove { name: "Shop".into() })
        };
        assert!(result.unwrap().contains("tidying up"));
        assert!(root.join(JOURNAL).exists());
        recover(&root).unwrap();
        let inv = inventory(&root).unwrap();
        assert_eq!(inv.plugins[0].removed, !switch);
        assert!(!folder(&root, "Shop", true).exists());
    }
}

#[test]
fn reg_1222_o2_manual_and_removed_identities_survive_start() {
    let root = fixture();
    for name in ["Hand", "Removed", "Tracked"] {
        plugin(&root, name, "[]");
    }
    run(&root, Action::Remove { name: "Removed".into() }).unwrap();
    run(
        &root,
        Action::SaveConfig {
            name: "Tracked".into(),
            file: "config.json".into(),
            revision: read_config(&root, "Tracked", "config.json").unwrap().revision,
            text: "{}".into(),
        },
    )
    .unwrap();
    let before = inventory(&root).unwrap();
    mark_started(&root).unwrap();
    let after = inventory(&root).unwrap();
    assert_ne!(before.revision, after.revision);
    for (a, b) in before.plugins.iter().zip(&after.plugins) {
        assert!(!a.edit_identity.is_empty(), "{}", a.name);
        assert_eq!(a.edit_identity, b.edit_identity);
    }
    // What a start of the plugin itself leaves behind is no change to it, as for a tracked one.
    for name in ["Hand", "Tracked"] {
        fs::write(folder(&root, name, true).join("OffsetCrash.json"), b"{}").unwrap();
        fs::write(folder(&root, name, true).join("made-at-start.json"), b"{}").unwrap();
    }
    let started = inventory(&root).unwrap();
    for (a, b) in after.plugins.iter().zip(&started.plugins) {
        assert_eq!(a.edit_identity, b.edit_identity, "{}", a.name);
    }
    let mut changed = dll();
    changed.push(1);
    fs::write(folder(&root, "Hand", true).join("Hand.dll"), changed).unwrap();
    assert_ne!(after.plugins[0].edit_identity, inventory(&root).unwrap().plugins[0].edit_identity);
    run(&root, Action::Rollback { name: "Removed".into() }).unwrap();
    assert_ne!(after.plugins[1].edit_identity, inventory(&root).unwrap().plugins[1].edit_identity);
}

/// ArkShop and others ship an annotated copy of their settings. It isn't JSON, and no plugin reads it.
#[test]
fn an_annotated_settings_example_is_installed_but_is_not_a_setting() {
    let root = fixture();
    let notes = b"{\n  \"a\": 1, // say \"a\": 2 for more\n}";
    let path = package(&root, &[("Shop/Commented.json", notes), ("Shop/config-commented.json", notes)]);
    let sha256 = inspect_zip(&path).unwrap().sha256;
    run(&root, Action::Install { path, sha256 }).unwrap();
    assert_eq!(inventory(&root).unwrap().plugins[0].configs, ["config.json"]);
    assert!(folder(&root, "Shop", true).join("Commented.json").exists());
    let path = package(&root, &[("Shop/other.json", b"{\"a\":1,\"a\":2}")]);
    let error = inspect_zip(&path).unwrap_err();
    assert!(error.contains("other.json") && error.contains("both called a"), "{error}");
}

#[test]
fn the_wrong_zip_says_what_it_is() {
    let root = fixture();
    let error = |entries: &[(&str, &[u8])]| inspect_zip(&package(&root, entries)).unwrap_err();
    assert!(error(&[("AsaApiLoader.exe", b"MZ")]).contains("ArkAPI itself"));
    assert!(error(&[("ShopEditor.exe", b"MZ")]).contains("ShopEditor.exe"));
    assert!(error(&[("Mail/Mail.dll", &dll())]).contains("more than one DLL"));
}

#[test]
#[ignore = "requires target/plugin-fixtures/Permissions-{1.03,1.1}.zip from the AsaApi bundles"]
fn permissions_publisher_pair_preserves_local_state() {
    let root = fixture();
    let install = |version: &str| {
        let path = PathBuf::from(format!("target/plugin-fixtures/Permissions-{version}.zip"));
        let sha256 = inspect_zip(&path).unwrap().sha256;
        run(&root, Action::Install { path, sha256 }).unwrap();
    };
    let version = || inventory(&root).unwrap().plugins[0].version.clone();
    install("1.03");
    assert_eq!(version(), "1.03");
    let live = folder(&root, "Permissions", true);
    let dll = live.join("Permissions.dll");
    let first = fs::read(&dll).unwrap();
    let config = live.join("config.json");
    let mut local = fs::read(&config).unwrap();
    local.extend_from_slice(b"\r\n ");
    fs::write(&config, &local).unwrap();
    toggle(&root, "Permissions", false).unwrap();
    install("1.1");
    assert!(!live.exists());
    toggle(&root, "Permissions", true).unwrap();
    assert_eq!(version(), "1.1");
    assert_ne!(fs::read(&dll).unwrap(), first);
    assert_eq!(fs::read(&config).unwrap(), local);
    assert!(!live.join("ONLY FOR DEVELOPERS").exists());
    mark_started(&root).unwrap();
    let db = live.join("Permissions.db");
    fs::write(&db, b"post-update data").unwrap();
    run(
        &root,
        Action::RollbackBinaries {
            name: "Permissions".into(),
            compatibility_confirmed: true,
        },
    )
    .unwrap();
    assert_eq!(fs::read(dll).unwrap(), first);
    assert_eq!(fs::read(config).unwrap(), local);
    assert_eq!(fs::read(db).unwrap(), b"post-update data");
    assert_eq!(version(), "1.03");
}

#[test]
fn updating_an_adopted_plugin_respects_local_documents() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    let doc = folder(&root, "Shop", true).join("README.md");
    fs::write(&doc, b"local").unwrap();
    adopt(&root, "Shop");
    let update = |files: &[(&str, &[u8])]| {
        let path = package(&root, files);
        let sha256 = inspect_zip(&path).unwrap().sha256;
        run(&root, Action::Install { path, sha256 })
    };
    // Publishers change these in most releases, so a different one never blocks the update.
    update(&[("Shop/README.md", b"publisher")]).unwrap();
    assert_eq!(fs::read(&doc).unwrap(), b"local");
    update(&[("Shop/README.md", b"local")]).unwrap();
    assert!(!manifest(&root).unwrap().managed["Shop"].owned.contains_key("README.md"));
    update(&[]).unwrap();
    assert_eq!(fs::read(doc).unwrap(), b"local");
}

#[test]
fn after_launch_restores_only_owned_programs_with_compatibility_evidence() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    adopt(&root, "Shop");
    let path = package(&root, &[("Shop/asset.txt", b"new asset")]);
    let sha256 = inspect_zip(&path).unwrap().sha256;
    run(&root, Action::Install { path, sha256 }).unwrap();
    mark_started(&root).unwrap();
    let folder = folder(&root, "Shop", true);
    fs::write(folder.join("config.json"), br#"{"key":"changed"}"#).unwrap();
    fs::write(folder.join("data.db"), b"earned progress").unwrap();
    assert!(run(&root, Action::Rollback { name: "Shop".into() }).is_err());
    let rollback = |compatibility_confirmed| Action::RollbackBinaries {
        name: "Shop".into(),
        compatibility_confirmed,
    };
    assert!(run(&root, rollback(false)).is_err());
    run(&root, rollback(true)).unwrap();
    assert_eq!(fs::read(folder.join("data.db")).unwrap(), b"earned progress");
    assert_eq!(fs::read(folder.join("config.json")).unwrap(), br#"{"key":"changed"}"#);
    assert!(!folder.join("asset.txt").exists());
    assert_eq!(inventory(&root).unwrap().plugins[0].version, "1.20");
}

#[test]
fn expired_review_and_changed_payload_are_refused_but_exact_retry_is_durable() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    let rev = inventory(&root).unwrap().revision;
    let expired = format!("1:{}", rev.split_once(':').unwrap().1);
    let action = Action::SetEnabled {
        name: "Shop".into(),
        enabled: false,
    };
    assert!(apply(&root, "2.11", &expired, &action).is_err());
    let result = apply(&root, "2.11", &rev, &action).unwrap();
    assert_eq!(apply(&root, "2.11", &rev, &action).unwrap(), result);
    assert!(apply(&root, "2.11", &rev, &Action::Remove { name: "Shop".into() }).is_err());
    assert_eq!(inventory(&root).unwrap().history.len(), 1);
}

#[test]
fn launch_requires_both_managed_fingerprints() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    adopt(&root, "Shop");
    let original = manifest(&root).unwrap();
    for missing in ["Shop.dll", "PluginInfo.json"] {
        let mut incomplete = original.clone();
        incomplete.managed.get_mut("Shop").unwrap().owned.remove(missing).unwrap();
        publish(&root, &incomplete).unwrap();
        assert!(check_start(&root).is_err());
        assert!(mark_started(&root).is_err());
    }
}

#[test]
fn lost_ownership_and_resurrected_disabled_folders_block_loading() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    adopt(&root, "Shop");
    toggle(&root, "Shop", false).unwrap();
    plugin(&root, "Shop", "[]");
    assert!(mark_started(&root).is_err());
    fs::remove_file(root.join(MANIFEST)).unwrap();
    assert!(managed_names(&root).is_err());
}

#[test]
fn hardlinks_cannot_be_edited_or_moved_as_part_of_a_plugin() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    let file = folder(&root, "Shop", true).join("config.json");
    fs::hard_link(file, root.join("alias.json")).unwrap();
    assert!(read_config(&root, "Shop", "config.json").is_err());
    assert!(run(&root, Action::Remove { name: "Shop".into() }).is_err());
}

#[test]
#[cfg(all(feature = "desktop", windows))]
fn stopped_recovery_requires_the_reviewed_journal_and_shared_installation() {
    let temp = paths::TestDir::new("hub-plugin-repair");
    let (engine, root) = shared_install(&temp);
    let profiles = engine.plugin_profiles(&root).unwrap();
    plugin(&root, "Shop", "[]");
    adopt(&root, "Shop");
    assert!(pending_recovery(&root).unwrap().is_none());
    transaction::INTERRUPT.with(|p| p.set(3));
    assert!(std::panic::catch_unwind(|| toggle(&root, "Shop", false)).is_err());
    let token = pending_recovery(&root).unwrap().unwrap();
    assert!(engine.repair_plugins(0, &root, &profiles, "another change").is_err());
    assert!(engine.repair_plugins(0, &root, &profiles[1..], &token).is_err());
    engine.live()[1].state = crate::engine::State::Running;
    assert!(engine.repair_plugins(0, &root, &profiles, &token).is_err());
    engine.live()[1].state = crate::engine::State::Stopped;
    assert_eq!(pending_recovery(&root).unwrap().as_ref(), Some(&token));
    engine.repair_plugins(0, &root, &profiles, &token).unwrap();
    assert!(pending_recovery(&root).unwrap().is_none());
    assert!(inventory(&root).unwrap().plugins[0].enabled);
}

#[test]
fn power_loss_restores_exactly_one_complete_state_even_when_recovery_is_interrupted() {
    for point in 1..=8 {
        let root = fixture();
        plugin(&root, "Shop", "[]");
        adopt(&root, "Shop");
        let before = inventory(&root).unwrap().history;
        transaction::INTERRUPT.with(|p| p.set(if point < 6 { point } else { 4 }));
        assert!(std::panic::catch_unwind(|| toggle(&root, "Shop", false)).is_err());
        if point >= 6 {
            transaction::INTERRUPT.with(|p| p.set(point));
            assert!(std::panic::catch_unwind(|| recover(&root)).is_err());
        }
        recover(&root).unwrap();
        recover(&root).unwrap();
        let committed = point == 5;
        assert_eq!(folder(&root, "Shop", false).exists(), committed);
        assert_eq!(folder(&root, "Shop", true).exists(), !committed);
        let now = inventory(&root).unwrap();
        assert_eq!(now.history != before, committed);
        assert_eq!(now.plugins[0].enabled, !committed);
        assert!(now.plugins[0].warnings.is_empty());
        assert!(!root.join(JOURNAL).exists());
    }
}

#[test]
fn recovery_keeps_all_copies_on_conflicting_evidence() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    adopt(&root, "Shop");
    transaction::INTERRUPT.with(|p| p.set(3));
    assert!(std::panic::catch_unwind(|| toggle(&root, "Shop", false)).is_err());
    let changed = folder(&root, "Shop", false).join("config.json");
    fs::write(&changed, b"changed externally").unwrap();
    assert!(recover(&root).is_err());
    assert!(root.join(JOURNAL).exists());
    assert_eq!(fs::read(&changed).unwrap(), b"changed externally");
}
fn update_zip(root: &Path, name: &str, info: &str, settings: &str) -> Update {
    let path = root.join(format!("{name}.zip"));
    let mut writer = zip::ZipWriter::new(File::create(&path).unwrap());
    let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let mut data = dll();
    data.push(42);
    for (file, bytes) in [
        (format!("{name}.dll"), data.as_slice()),
        ("PluginInfo.json".into(), info.as_bytes()),
        ("config.json".into(), settings.as_bytes()),
    ] {
        writer.start_file(format!("{name}/{file}"), opts).unwrap();
        writer.write_all(bytes).unwrap();
    }
    writer.finish().unwrap();
    let sha256 = inspect_zip(&path).unwrap().sha256;
    Update {
        path,
        sha256,
        name: name.into(),
        merges: BTreeMap::new(),
    }
}

fn pair(root: &Path) -> Vec<Update> {
    let mut updates = Vec::new();
    for name in ["Shop", "Chat"] {
        plugin(root, name, "[]");
        adopt(root, name);
        updates.push(update_zip(root, name, r#"{"Version":2.0}"#, r#"{"key":"new"}"#));
    }
    toggle(root, "Chat", false).unwrap();
    updates
}

#[test]
fn batch_recovers_both_versions_and_enabled_states_at_every_move() {
    for point in [1, 2, 3, 9, 10, 4, 5, 6, 7, 8] {
        let root = fixture();
        let packages = pair(&root);
        let old = inventory(&root).unwrap().history;
        let recovery = (6..=8).contains(&point);
        transaction::INTERRUPT.with(|p| p.set(if recovery { 4 } else { point }));
        assert!(std::panic::catch_unwind(|| run(&root, Action::UpdateSelected { packages })).is_err());
        if recovery {
            transaction::INTERRUPT.with(|p| p.set(point));
            assert!(std::panic::catch_unwind(|| recover(&root)).is_err());
        }
        recover(&root).unwrap();
        recover(&root).unwrap();
        let inv = inventory(&root).unwrap();
        assert_eq!(inv.history != old, point == 5);
        assert_eq!(inv.plugins.len(), 2);
        for p in &inv.plugins {
            assert_eq!(p.enabled, p.name == "Shop");
            assert_eq!(p.version, if point == 5 { "2.0" } else { "1.20" });
            assert!(p.warnings.is_empty());
            assert!(!folder(&root, &p.name, !p.enabled).exists());
            assert_eq!(read_config(&root, &p.name, "config.json").unwrap().text, r#"{"key":"local"}"#);
        }
        assert!(!root.join(JOURNAL).exists());
    }
}

#[test]
fn selected_packages_fail_together_and_retry_exactly_once() {
    let root = fixture();
    let updates = pair(&root);
    let before = manifest(&root).unwrap();
    let mut tampered = updates.clone();
    tampered[1].sha256 = "0".repeat(64);
    let mut wrong = updates.clone();
    wrong[1].name = "Another".into();
    for packages in [
        vec![],
        vec![updates[0].clone(); MAX_UPDATES + 1],
        vec![updates[0].clone(); 2],
        tampered,
        wrong,
    ] {
        assert!(run(&root, Action::UpdateSelected { packages }).is_err());
        assert!(manifest(&root).unwrap() == before);
        assert!(!root.join(JOURNAL).exists());
    }
    let revision = inventory(&root).unwrap().revision;
    let action = Action::UpdateSelected { packages: updates };
    let _lock = lock(&root).unwrap();
    let result = apply(&root, "2.11", &revision, &action).unwrap();
    assert_eq!(apply(&root, "2.11", &revision, &action).unwrap(), result);
    let after = manifest(&root).unwrap();
    assert_eq!(after.history.len(), before.history.len() + 1);
    assert_eq!(after.managed["Shop"].version, "2.0");
    assert_eq!(after.managed["Chat"].version, "2.0");
    assert!(!after.managed["Chat"].enabled);
}

#[test]
fn batch_validates_the_final_dependency_graph_instead_of_intermediate_versions() {
    let root = fixture();
    plugin(&root, "Chat", "[]");
    plugin(&root, "Shop", r#"["Chat"]"#);
    adopt(&root, "Chat");
    adopt(&root, "Shop");
    let chat = update_zip(&root, "Chat", r#"{"Version":2,"Dependencies":["Shop"]}"#, "{}");
    let shop = update_zip(&root, "Shop", r#"{"Version":2}"#, "{}");
    assert!(run(
        &root,
        Action::UpdateSelected {
            packages: vec![chat.clone()]
        }
    )
    .is_err());
    run(
        &root,
        Action::UpdateSelected {
            packages: vec![chat, shop],
        },
    )
    .unwrap();
    assert!(inventory(&root).unwrap().plugins.iter().all(|p| p.version == "2"));
}

#[test]
fn merged_update_rechecks_review_and_restores_exact_predecessor() {
    let root = fixture();
    let old = r#"{"rate":1,"custom":2,"list":[1]}"#;
    let local = r#"{"rate":1,"custom":8,"list":[1],"extra":12345678901234567890}"#;
    let new = r#"{"rate":2,"custom":4,"list":[2],"flag":true}"#;
    let initial = update_zip(&root, "Shop", r#"{"Version":1}"#, old);
    run(
        &root,
        Action::Install {
            path: initial.path,
            sha256: initial.sha256,
        },
    )
    .unwrap();
    let file = folder(&root, "Shop", true).join("config.json");
    let bytes = [b"\xef\xbb\xbf".as_slice(), local.as_bytes()].concat();
    fs::write(&file, &bytes).unwrap();
    let mut update = update_zip(&root, "Shop", r#"{"Version":2}"#, new);
    let proposal = crate::plugin_merge::propose(old, local, new).unwrap();
    update.merges.insert(
        "config.json".into(),
        MergeChoice {
            revision: sha(&bytes),
            result: sha(proposal.text.as_bytes()),
        },
    );
    let action = |u: Update| Action::UpdateSelected { packages: vec![u] };
    let mut wrong = update.clone();
    wrong.merges.get_mut("config.json").unwrap().result = "0".repeat(64);
    assert!(run(&root, action(wrong)).is_err());
    fs::write(&file, local).unwrap();
    assert!(run(&root, action(update.clone())).is_err());
    fs::write(&file, &bytes).unwrap();
    run(&root, action(update)).unwrap();
    assert_eq!(
        fs::read(&file).unwrap(),
        [b"\xef\xbb\xbf".as_slice(), proposal.text.as_bytes()].concat()
    );
    assert_eq!(read_defaults(&root, "Shop", "config.json").unwrap().text, new);
    run(&root, Action::Rollback { name: "Shop".into() }).unwrap();
    assert_eq!(fs::read(&file).unwrap(), bytes);
    assert_eq!(read_defaults(&root, "Shop", "config.json").unwrap().text, old);
}

#[test]
fn schema_is_checked_during_staging_saving_and_transition_to_a_supported_version() {
    let root = fixture();
    let name = "Permissions";
    let invalid = r#"{"ClusterSyncTime":1}"#;
    let info = r#"{"Version":1.2,"FullName":"Ark:SA Permissions"}"#;
    let initial = update_zip(&root, name, r#"{"Version":1}"#, invalid);
    run(
        &root,
        Action::Install {
            path: initial.path,
            sha256: initial.sha256,
        },
    )
    .unwrap();
    let update = update_zip(&root, name, info, r#"{"ClusterSyncTime":30}"#);
    assert!(run(
        &root,
        Action::UpdateSelected {
            packages: vec![update.clone()]
        }
    )
    .is_err());
    let file = folder(&root, name, true).join("config.json");
    fs::write(&file, r#"{"ClusterSyncTime":30}"#).unwrap();
    run(&root, Action::UpdateSelected { packages: vec![update] }).unwrap();
    let config = read_config(&root, name, "config.json").unwrap();
    assert!(config.schema.is_some());
    for action in [
        Action::StageConfig {
            name: name.into(),
            file: "config.json".into(),
            text: invalid.into(),
            revision: config.revision.clone(),
        },
        Action::SaveConfig {
            name: name.into(),
            file: "config.json".into(),
            text: invalid.into(),
            revision: config.revision.clone(),
        },
    ] {
        assert!(run(&root, action).unwrap_err().contains("ClusterSyncTime"));
    }
    assert!(inventory(&root).unwrap().plugins[0].staged.is_empty());
    assert_eq!(fs::read_to_string(&file).unwrap(), config.text);
}

#[test]
fn installing_an_older_zip_cannot_bypass_the_database_compatibility_review() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    let dir = folder(&root, "Shop", true);
    let info = dir.join("PluginInfo.json");
    fs::write(&info, br#"{"Version":3.00,"MinApiVersion":2.10,"Dependencies":[]}"#).unwrap();
    // This owned symbol file will be absent from the older package.
    fs::write(dir.join("Shop.pdb"), b"symbols").unwrap();
    let db = dir.join("player-data");
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch("CREATE TABLE players(id INTEGER); INSERT INTO players VALUES(1); PRAGMA user_version=3;")
        .unwrap();
    adopt(&root, "Shop");
    let before = (fs::read(&db).unwrap(), fs::read(&info).unwrap());
    let path = package(&root, &[]);
    let sha256 = inspect_zip(&path).unwrap().sha256;
    let reason = run(&root, Action::Install { path, sha256 }).unwrap_err();
    assert!(reason.contains("older package"), "{reason}");
    assert_eq!(before, (fs::read(&db).unwrap(), fs::read(&info).unwrap()));
    assert!(!root.join(JOURNAL).exists());
}

#[test]
fn batch_and_program_rollback_preserve_a_migrated_sqlite_database() {
    let root = fixture();
    let packages = pair(&root);
    let db = folder(&root, "Shop", true).join("shop.db");
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch("CREATE TABLE players(id INTEGER PRIMARY KEY, points INTEGER); INSERT INTO players VALUES(1, 10);")
            .unwrap();
    }
    run(&root, Action::UpdateSelected { packages }).unwrap();
    mark_started(&root).unwrap();
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch("BEGIN; ALTER TABLE players ADD COLUMN earned INTEGER DEFAULT 0; UPDATE players SET points=35, earned=25; PRAGMA user_version=2; COMMIT;").unwrap();
    }
    let migrated = fs::read(&db).unwrap();
    assert!(run(&root, Action::Rollback { name: "Shop".into() }).is_err());
    run(
        &root,
        Action::RollbackBinaries {
            name: "Shop".into(),
            compatibility_confirmed: true,
        },
    )
    .unwrap();
    assert_eq!(fs::read(&db).unwrap(), migrated);
    let conn = rusqlite::Connection::open(&db).unwrap();
    assert_eq!(
        conn.query_row("SELECT points, earned FROM players WHERE id=1", [], |r| Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?
        )))
        .unwrap(),
        (35, 25)
    );
    assert_eq!(
        conn.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0)).unwrap(),
        "ok"
    );
    assert_eq!(conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
}

fn fixture() -> paths::TestDir {
    let root = paths::TestDir::new("hub-plugins");
    fs::create_dir_all(root.join(ACTIVE)).unwrap();
    root
}
fn dll() -> Vec<u8> {
    let mut bytes = vec![0u8; 90];
    bytes[..2].copy_from_slice(b"MZ");
    bytes[60] = 64;
    bytes[64..70].copy_from_slice(b"PE\0\0\x64\x86");
    bytes[87] = 0x20;
    bytes[88] = 11;
    bytes[89] = 2;
    bytes
}
fn plugin(root: &Path, name: &str, deps: &str) {
    let dir = folder(root, name, true);
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join(format!("{name}.dll")), dll()).unwrap();
    fs::write(
        dir.join("PluginInfo.json"),
        format!(r#"{{"Version":1.20,"MinApiVersion":2.10,"Dependencies":{deps}}}"#),
    )
    .unwrap();
    fs::write(dir.join("config.json"), br#"{"key":"local"}"#).unwrap();
}
fn run(root: &Path, action: Action) -> Result<String> {
    let _lock = lock(root)?;
    let revision = inventory(root)?.revision;
    apply(root, "2.11", &revision, &action)
}
/// Record a plugin the way its first change would, without making a change.
pub(super) fn adopt(root: &Path, name: &str) {
    let inventory = inventory(root).unwrap();
    let p = inventory.plugins.iter().find(|p| p.name == name).unwrap();
    let files = transaction::tree(&folder(root, name, p.enabled), None).unwrap();
    let mut manifest = manifest(root).unwrap();
    manifest.managed.insert(name.into(), transaction::first_record(p, &files));
    private::create(&root.join(STORE)).unwrap();
    config::atomic_write(&root.join(STORE).join("managed"), b"1").unwrap();
    publish(root, &manifest).unwrap();
}
fn toggle(root: &Path, name: &str, enabled: bool) -> Result<String> {
    run(
        root,
        Action::SetEnabled {
            name: name.into(),
            enabled,
        },
    )
}
fn package(root: &Path, extra: &[(&str, &[u8])]) -> PathBuf {
    package_with(root, &dll(), extra)
}
fn package_with(root: &Path, data: &[u8], extra: &[(&str, &[u8])]) -> PathBuf {
    let path = root.join("update.zip");
    let mut writer = zip::ZipWriter::new(File::create(&path).unwrap());
    let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let files: [(&str, &[u8]); 3] = [
        ("Shop/Shop.dll", data),
        ("Shop/PluginInfo.json", br#"{"Version":2.00,"MinApiVersion":2.11}"#),
        ("Shop/config.json", br#"{"key":"new"}"#),
    ];
    for (file, bytes) in files.iter().chain(extra) {
        writer.start_file(*file, opts).unwrap();
        writer.write_all(bytes).unwrap();
    }
    writer.finish().unwrap();
    path
}
#[test]
fn discovery_is_read_only_and_preserves_exact_tokens() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    let inv = inventory(&root).unwrap();
    assert_eq!(inv.plugins[0].version, "1.20");
    assert_eq!(inv.plugins[0].min_api_version, "2.10");
    assert_eq!(inv.plugins[0].configs, ["config.json"]);
    assert!(!root.join(STORE).exists());
    assert!(!root.join(".hub-plugins.lock").exists());
    assert!(read_config(&root, "Shop", "PluginInfo.json").is_err());
    assert!(read_config(&root, "Shop", "../config.json").is_err());
    assert!(read_config(&root, "../Shop", "config.json").is_err());
}
#[test]
fn lock_excludes_a_second_writer_and_releases_on_drop() {
    let root = fixture();
    let first = lock(&root).unwrap();
    assert!(lock(&root).is_err());
    // A concurrent fork duplicates the open file description until exec.
    // Its copy must not keep the writer claim alive after the guard drops.
    #[cfg(unix)]
    let _inherited = first.0.try_clone().unwrap();
    drop(first);
    #[cfg(windows)]
    assert!(!root.join(".hub-plugins.lock").exists());
    lock(&root).unwrap();
}
#[test]
fn dependents_and_essential_plugins_prevent_disable_or_removal() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    plugin(&root, "Mail", r#"["Shop"]"#);
    adopt(&root, "Shop");
    adopt(&root, "Mail");
    assert!(toggle(&root, "Shop", false).unwrap_err().contains("Mail"));
    toggle(&root, "Mail", false).unwrap();
    fs::write(
        root.join("config.json"),
        br#"{"settings":{"EssentialPlugins":{"Enable":true,"Plugins":["Shop"]}}}"#,
    )
    .unwrap();
    assert!(toggle(&root, "Shop", false).is_err());
    assert!(run(&root, Action::Remove { name: "Shop".into() }).is_err());
    assert!(folder(&root, "Shop", true).exists());
}
#[test]
fn graph_rejects_cycles_and_incompatible_api() {
    let root = fixture();
    plugin(&root, "Shop", r#"["Mail"]"#);
    plugin(&root, "Mail", r#"["Shop"]"#);
    let plugins = inventory(&root).unwrap().plugins;
    assert!(metadata::graph(&plugins, "2.11").unwrap_err().contains("cyclic"));
    assert!(metadata::graph(&plugins, "2.09").unwrap_err().contains("requires ArkAPI"));
}
#[test]
fn disabled_update_preserves_live_data_and_rollback_restores_prior_package() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    fs::write(folder(&root, "Shop", true).join("data.db"), b"player data").unwrap();
    adopt(&root, "Shop");
    toggle(&root, "Shop", false).unwrap();
    let path = package(&root, &[]);
    let p = inspect_zip(&path).unwrap();
    assert_eq!(p.version, "2.00");
    run(&root, Action::Install { path, sha256: p.sha256 }).unwrap();
    assert!(!folder(&root, "Shop", true).exists());
    assert_eq!(read_config(&root, "Shop", "config.json").unwrap().text, r#"{"key":"local"}"#);
    assert_eq!(fs::read(folder(&root, "Shop", false).join("data.db")).unwrap(), b"player data");
    assert_eq!(inventory(&root).unwrap().plugins[0].version, "2.00");
    run(&root, Action::Rollback { name: "Shop".into() }).unwrap();
    assert_eq!(inventory(&root).unwrap().plugins[0].version, "1.20");
    assert!(!folder(&root, "Shop", true).exists());
    toggle(&root, "Shop", true).unwrap();
    assert_eq!(managed_names(&root).unwrap(), ["Shop"]);
}
fn install_with_readme(root: &Path) -> Action {
    let path = package(root, &[("Shop/README.md", b"original")]);
    let sha256 = inspect_zip(&path).unwrap().sha256;
    let install = Action::Install { path, sha256 };
    run(root, install.clone()).unwrap();
    install
}

#[test]
fn reg_1222_n1_accept_changed_and_deleted_package_files() {
    for deleted in [false, true] {
        let root = fixture();
        let install = install_with_readme(&root);
        let dir = folder(&root, "Shop", true);
        let doc = dir.join("README.md");
        if deleted {
            fs::remove_file(&doc).unwrap();
        } else {
            fs::write(&doc, b"mine").unwrap();
        }
        fs::write(dir.join("local.md"), b"private").unwrap();
        fs::write(dir.join("players.db"), b"progress").unwrap();
        let remove = Action::Remove { name: "Shop".into() };
        let undo = Action::Rollback { name: "Shop".into() };
        let refused = [
            toggle(&root, "Shop", false),
            run(&root, install.clone()),
            run(&root, remove.clone()),
        ];
        let review = review_local_files(&root, "Shop").unwrap();
        let Action::Readopt {
            changed, deleted: gone, ..
        } = &review
        else {
            unreachable!()
        };
        let named = if deleted { (gone, changed) } else { (changed, gone) };
        assert_eq!(named, (&vec!["README.md".to_owned()], &vec![]));
        run(&root, review).unwrap();
        for result in refused {
            let reason = result.unwrap_err();
            assert!(
                reason.contains("Shop") && reason.contains("README.md") && reason.contains("Use these files"),
                "{reason}"
            );
        }
        let check = || {
            let record = manifest(&root).unwrap().managed.remove("Shop").unwrap();
            let expected = (!deleted).then(|| sha(b"mine"));
            assert_eq!(record.owned.get("README.md"), expected.as_ref());
            assert_eq!(fs::read(&doc).ok(), (!deleted).then(|| b"mine".to_vec()));
            for leaf in ["config.json", "local.md", "players.db"] {
                assert!(!record.owned.contains_key(leaf));
            }
            assert_eq!(fs::read(dir.join("players.db")).unwrap(), b"progress");
        };
        check();
        toggle(&root, "Shop", false).unwrap();
        toggle(&root, "Shop", true).unwrap();
        run(&root, install).unwrap();
        assert_eq!(fs::read(&doc).unwrap(), b"original");
        run(&root, undo.clone()).unwrap();
        check();
        run(&root, remove).unwrap();
        run(&root, undo).unwrap();
        check();
    }
}

/// The program is still the package's, so its checksum stays on record for the block list and its defaults for the next update.
#[test]
fn reg_1222_n1_a_changed_document_does_not_forget_the_package() {
    let root = fixture();
    let install = install_with_readme(&root);
    let dir = folder(&root, "Shop", true);
    let package = || manifest(&root).unwrap().managed["Shop"].package_hash.clone();
    let known = package();
    assert!(known.is_some());
    run(&root, install).unwrap();
    mark_started(&root).unwrap();
    for deleted in [false, true] {
        if deleted {
            fs::remove_file(dir.join("README.md")).unwrap();
        } else {
            fs::write(dir.join("README.md"), b"mine").unwrap();
        }
        run(&root, review_local_files(&root, "Shop").unwrap()).unwrap();
        assert_eq!(package(), known);
        assert!(read_defaults(&root, "Shop", "config.json").is_ok());
    }
    let back = Action::RollbackBinaries {
        name: "Shop".into(),
        compatibility_confirmed: true,
    };
    run(&root, back).unwrap();
    assert_eq!(fs::read(dir.join("README.md")).unwrap(), b"original");
    let mut bytes = dll();
    bytes.push(17);
    fs::write(dir.join("Shop.dll"), bytes).unwrap();
    run(&root, review_local_files(&root, "Shop").unwrap()).unwrap();
    assert!(package().is_none());
    assert!(read_defaults(&root, "Shop", "config.json").is_err());
}

/// Windows opens the file under either name, but a change compares the exact names in the folder.
#[test]
fn reg_1222_n1_a_file_renamed_in_case_only_can_be_accepted() {
    let root = fixture();
    let path = package(&root, &[("Shop/docs/README.md", b"original")]);
    let sha256 = inspect_zip(&path).unwrap().sha256;
    run(&root, Action::Install { path, sha256 }).unwrap();
    let docs = folder(&root, "Shop", true).join("docs");
    fs::rename(docs.join("README.md"), docs.join("readme.md")).unwrap();
    assert!(toggle(&root, "Shop", false).unwrap_err().contains("Use these files"));
    run(&root, review_local_files(&root, "Shop").unwrap()).unwrap();
    toggle(&root, "Shop", false).unwrap();
    let docs = folder(&root, "Shop", false).join("docs");
    assert_eq!(fs::read(docs.join("readme.md")).unwrap(), b"original");
}

#[test]
fn reg_1222_n1_confirm_only_the_reviewed_files() {
    let root = fixture();
    install_with_readme(&root);
    let dir = folder(&root, "Shop", true);
    let doc = dir.join("README.md");
    fs::write(dir.join("PluginInfo.json"), br#"{"Version":3}"#).unwrap();
    let before = fs::read(root.join(MANIFEST)).unwrap();
    for changed in [Some("changed"), None, Some("back")] {
        let review = review_local_files(&root, "Shop").unwrap();
        if let Some(text) = changed {
            fs::write(&doc, text).unwrap();
        } else {
            fs::remove_file(&doc).unwrap();
        }
        assert!(run(&root, review).unwrap_err().contains("Choose Cancel"));
        assert_eq!(fs::read(root.join(MANIFEST)).unwrap(), before);
    }
    fs::remove_file(dir.join("Shop.dll")).unwrap();
    assert!(review_local_files(&root, "Shop").is_err());
}

#[cfg(windows)]
#[test]
fn reg_1222_n1_locked_document_is_not_a_deletion() {
    use std::os::windows::fs::OpenOptionsExt;
    let root = fixture();
    install_with_readme(&root);
    let doc = folder(&root, "Shop", true).join("README.md");
    fs::write(&doc, b"mine").unwrap();
    let reviewed = review_local_files(&root, "Shop").unwrap();
    let held = File::options().read(true).share_mode(0).open(&doc).unwrap();
    assert!(review_local_files(&root, "Shop").is_err());
    assert!(run(&root, reviewed.clone()).is_err());
    assert_eq!(manifest(&root).unwrap().managed["Shop"].owned["README.md"], sha(b"original"));
    drop(held);
    run(&root, reviewed).unwrap();
}

#[test]
fn re_adoption_requires_the_reviewed_binary_and_metadata() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    adopt(&root, "Shop");
    let dir = folder(&root, "Shop", true);
    let expected = review_local_files(&root, "Shop").unwrap();
    let mut bytes = dll();
    bytes.push(17);
    fs::write(dir.join("Shop.dll"), &bytes).unwrap();
    assert!(check_start(&root).is_err());
    assert!(run(&root, expected).is_err());
    let stale = review_local_files(&root, "Shop").unwrap();
    fs::write(dir.join("PluginInfo.json"), br#"{"Version":3.1,"Dependencies":["Missing"]}"#).unwrap();
    assert!(run(&root, review_local_files(&root, "Shop").unwrap()).is_err());
    assert!(check_start(&root).is_err());
    fs::write(dir.join("PluginInfo.json"), br#"{"Version":3.1}"#).unwrap();
    assert!(run(&root, stale).is_err());
    let symbols = dir.join("Shop.pdb");
    fs::write(&symbols, b"old").unwrap();
    let stale = review_local_files(&root, "Shop").unwrap();
    fs::write(&symbols, b"new").unwrap();
    assert!(run(&root, stale).is_err());
    run(&root, review_local_files(&root, "Shop").unwrap()).unwrap();
    check_start(&root).unwrap();
    toggle(&root, "Shop", false).unwrap();
    toggle(&root, "Shop", true).unwrap();
    assert_eq!(fs::read(dir.join("Shop.dll")).unwrap(), bytes);
    assert!(inventory(&root).unwrap().plugins[0].warnings.is_empty());
}
#[test]
fn sibling_launch_waits_for_a_short_installation_claim() {
    let root = fixture();
    let lock = lock(&root).unwrap();
    std::thread::scope(|s| {
        let other = s.spawn(|| start_lock(&root));
        std::thread::sleep(std::time::Duration::from_millis(150));
        drop(lock);
        other.join().unwrap().unwrap();
    });
}
/// Windows refuses the name for a moment after the last claim closes, as "access denied" and not as "in use".
#[cfg(windows)]
#[test]
fn a_launch_waits_while_windows_removes_the_last_claim() {
    use std::os::windows::fs::OpenOptionsExt;
    const DELETE_ON_CLOSE: u32 = 0x0400_0000;
    let root = fixture();
    let open = |flags: u32| {
        let mut options = File::options();
        options.create(true).read(true).write(true).share_mode(7).custom_flags(flags);
        options.open(root.join(".hub-plugins.lock")).unwrap()
    };
    let still_open = open(0);
    drop(open(DELETE_ON_CLOSE));
    assert!(lock(&root).is_err(), "a change by hand fails at once");
    std::thread::scope(|s| {
        let launch = s.spawn(|| start_lock(&root));
        std::thread::sleep(std::time::Duration::from_millis(150));
        drop(still_open);
        launch.join().unwrap().unwrap();
    });
}
#[test]
fn adoption_recovery_never_replaces_the_original_folder() {
    // Older versions recorded a plugin in a change of its own. Each step is a point where one could have stopped.
    for step in [1, 4, 5] {
        let root = fixture();
        plugin(&root, "Shop", "[]");
        let live = folder(&root, "Shop", true);
        let id = root_id(&live).unwrap();
        let old = manifest(&root).unwrap();
        let mut new = old.clone();
        let files = transaction::tree(&live, None).unwrap();
        let shop = &inventory(&root).unwrap().plugins[0];
        new.managed.insert("Shop".into(), transaction::first_record(shop, &files));
        let hash = sha(&encode(&files).unwrap());
        let stage = "0123456789abcdef";
        private::create(&root.join(STORE)).unwrap();
        fs::create_dir(root.join(STORE).join(stage)).unwrap();
        let journal = serde_json::json!({
            "members": [{
                "baseline_only": true, "id": stage, "name": "Shop",
                "source": true, "target": true, "before": hash, "after": hash,
            }],
            "old": old, "new": new, "old_present": false, "committed": step == 5,
        });
        fs::write(root.join(JOURNAL), serde_json::to_vec(&journal).unwrap()).unwrap();
        if step >= 4 {
            publish(&root, &new).unwrap();
        }
        recover(&root).unwrap();
        recover(&root).unwrap();
        assert!(root_id(&live).unwrap() == id);
        assert_eq!(inventory(&root).unwrap().plugins[0].managed, step == 5);
    }
}
#[test]
fn switches_keep_folder_identity_and_reinstall_restores_data_and_state() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    let live = folder(&root, "Shop", true);
    fs::write(live.join("Shop.pdb"), b"old symbols").unwrap();
    fs::write(live.join("shop.db"), b"progress").unwrap();
    let id = root_id(&live).unwrap();
    adopt(&root, "Shop");
    assert!(root_id(&live).unwrap() == id);
    toggle(&root, "Shop", false).unwrap();
    let off = folder(&root, "Shop", false);
    // A shared Windows folder needs a private copy on the first switch.
    #[cfg(not(windows))]
    assert!(root_id(&off).unwrap() == id);
    let private_id = root_id(&off).unwrap();
    toggle(&root, "Shop", true).unwrap();
    assert!(root_id(&live).unwrap() == private_id);
    toggle(&root, "Shop", false).unwrap();
    assert!(root_id(&off).unwrap() == private_id);
    run(&root, Action::Remove { name: "Shop".into() }).unwrap();
    let path = package(&root, &[("Shop/Shop.pdb", b"new symbols"), ("Shop/LICENSE", b"license")]);
    let sha256 = inspect_zip(&path).unwrap().sha256;
    run(&root, Action::Install { path, sha256 }).unwrap();
    assert!(!live.exists());
    assert_eq!(fs::read(off.join("Shop.pdb")).unwrap(), b"new symbols");
    assert_eq!(fs::read(off.join("shop.db")).unwrap(), b"progress");
    assert_eq!(read_config(&root, "Shop", "config.json").unwrap().text, r#"{"key":"local"}"#);
    run(&root, Action::Rollback { name: "Shop".into() }).unwrap();
    assert_eq!(fs::read(off.join("Shop.pdb")).unwrap(), b"old symbols");
}
#[test]
fn removed_plugin_can_be_recovered_without_touching_other_plugins() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    adopt(&root, "Shop");
    run(&root, Action::Remove { name: "Shop".into() }).unwrap();
    assert!(inventory(&root).unwrap().plugins[0].removed);
    run(&root, Action::Rollback { name: "Shop".into() }).unwrap();
    assert!(folder(&root, "Shop", true).exists());
}
#[test]
fn preparation_cleanup_requires_a_marker_and_never_deletes_an_outgoing_folder() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    adopt(&root, "Shop");
    for (marker, outgoing) in [(true, false), (false, false), (true, true)] {
        let id = config::new_id();
        let dir = transaction::stage(&root, &id).unwrap();
        fs::create_dir_all(dir.join("snapshot")).unwrap();
        if marker {
            fs::write(dir.join("preparing"), &id).unwrap();
        }
        if outgoing {
            fs::create_dir(dir.join("outgoing")).unwrap();
        }
        recover(&root).unwrap();
        assert_eq!(dir.exists(), !marker || outgoing);
    }
}
#[test]
fn settings_recovery_only_replaces_the_reviewed_file() {
    for step in [1, 3, 4, 5, 6] {
        let root = fixture();
        plugin(&root, "Shop", "[]");
        adopt(&root, "Shop");
        let dir = folder(&root, "Shop", true);
        let identity = root_id(&dir).unwrap();
        let before = read_config(&root, "Shop", "config.json").unwrap();
        let action = Action::SaveConfig {
            name: "Shop".into(),
            file: "config.json".into(),
            revision: before.revision,
            text: "{}".into(),
        };
        transaction::INTERRUPT.with(|p| p.set(if step == 6 { 4 } else { step }));
        assert!(std::panic::catch_unwind(|| run(&root, action)).is_err());
        fs::write(dir.join("player.db"), b"earned after save").unwrap();
        if step == 6 {
            transaction::INTERRUPT.with(|p| p.set(6));
            assert!(std::panic::catch_unwind(|| recover(&root)).is_err());
        }
        recover(&root).unwrap();
        if step == 5 {
            assert_eq!(read_config(&root, "Shop", "config.json").unwrap().text, "{}");
            assert!(inventory(&root).unwrap().plugins[0].rollback_note.contains("puts config.json back"));
            let m = manifest(&root).unwrap();
            let b = m.managed["Shop"].backup.as_ref().unwrap();
            assert!(transaction::stage(&root, &b.id).unwrap().join("snapshot").is_file());
            run(&root, Action::Rollback { name: "Shop".into() }).unwrap();
        }
        assert_eq!(read_config(&root, "Shop", "config.json").unwrap().text, before.text);
        assert_eq!(fs::read(dir.join("player.db")).unwrap(), b"earned after save");
        assert!(identity == root_id(&dir).unwrap());
    }
}
#[test]
fn edited_config_conflicts_and_possible_use_block_destructive_rollback() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    adopt(&root, "Shop");
    let config = read_config(&root, "Shop", "config.json").unwrap();
    let action = Action::SaveConfig {
        name: "Shop".into(),
        file: "config.json".into(),
        revision: config.revision,
        text: "{}".into(),
    };
    run(&root, action.clone()).unwrap();
    assert!(run(&root, action).is_err());
    mark_started(&root).unwrap();
    assert!(run(&root, Action::Rollback { name: "Shop".into() }).is_err());
    assert_eq!(read_config(&root, "Shop", "config.json").unwrap().text, "{}");
}
#[cfg(windows)]
#[test]
fn manual_update_allows_discarding_a_stale_proposal_before_readoption() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    adopt(&root, "Shop");
    let config = read_config(&root, "Shop", "config.json").unwrap();
    run(
        &root,
        Action::StageConfig {
            name: "Shop".into(),
            file: "config.json".into(),
            revision: config.revision,
            text: "{}".into(),
        },
    )
    .unwrap();
    fs::write(folder(&root, "Shop", true).join("PluginInfo.json"), br#"{"Version":2.0}"#).unwrap();
    assert!(review_local_files(&root, "Shop").is_err());
    assert!(run(
        &root,
        Action::ApplyConfig {
            name: "Shop".into(),
            file: "config.json".into(),
        },
    )
    .is_err());
    run(
        &root,
        Action::DiscardConfig {
            name: "Shop".into(),
            file: "config.json".into(),
        },
    )
    .unwrap();
    assert_eq!(read_config(&root, "Shop", "config.json").unwrap().text, config.text);
    assert!(check_start(&root).is_err());
    run(&root, review_local_files(&root, "Shop").unwrap()).unwrap();
    check_start(&root).unwrap();
}
#[cfg(windows)]
#[test]
fn proposals_are_encrypted_and_are_never_applied_by_start() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    adopt(&root, "Shop");
    let config = read_config(&root, "Shop", "config.json").unwrap();
    let text = r#"{"private":"draft-value"}"#;
    run(
        &root,
        Action::StageConfig {
            name: "Shop".into(),
            file: "config.json".into(),
            revision: config.revision,
            text: text.into(),
        },
    )
    .unwrap();
    assert!(!fs::read_to_string(root.join(MANIFEST)).unwrap().contains("draft-value"));
    mark_started(&root).unwrap();
    assert_eq!(read_config(&root, "Shop", "config.json").unwrap().text, config.text);
    run(
        &root,
        Action::ApplyConfig {
            name: "Shop".into(),
            file: "config.json".into(),
        },
    )
    .unwrap();
    assert_eq!(read_config(&root, "Shop", "config.json").unwrap().text, text);
}
#[test]
fn invalid_json_duplicate_keys_and_depth_are_refused() {
    assert!(metadata::check_config("config.json", r#"{"a":1,"\u0061":2}"#).is_err());
    assert!(metadata::check_config("config.json", r#"{"a":1,}"#).is_err());
    for depth in [64, 65] {
        let nested = format!("{}0{}", "[".repeat(depth), "]".repeat(depth));
        assert_eq!(metadata::check_config("config.json", &nested).is_ok(), depth == 64);
    }
}
#[test]
fn tampered_zips_and_hostile_names_never_publish() {
    let root = fixture();
    for name in [
        "Shop/../outside.ini",
        "Shop/CON.ini",
        "Shop/config.json:alternate.ini",
        "Shop/CONFIG.json",
        "Shop/setup.exe",
        "Shop/other.dll",
        "Shop/a./b.ini",
        "Other/test.ini",
    ] {
        let path = package(&root, &[(name, b"{}")]);
        assert!(inspect_zip(&path).is_err(), "accepted {name}");
    }
    let path = package(&root, &[]);
    let sha256 = inspect_zip(&path).unwrap().sha256;
    package(&root, &[("Shop/more.txt", b"different")]);
    assert!(run(&root, Action::Install { path, sha256 }).is_err());
    assert!(!folder(&root, "Shop", true).exists());
}
#[test]
fn collisions_pending_dll_and_binary_drift_are_never_overwritten() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    adopt(&root, "Shop");
    let path = folder(&root, "Shop", true);
    fs::write(path.join("Shop.dll.ArkApi"), [dll(), vec![1]].concat()).unwrap();
    assert!(toggle(&root, "Shop", false).is_err());
    fs::remove_file(path.join("Shop.dll.ArkApi")).unwrap();
    let mut changed = dll();
    changed.push(1);
    fs::write(path.join("Shop.dll"), changed).unwrap();
    assert!(toggle(&root, "Shop", false).is_err());
    fs::create_dir_all(folder(&root, "Shop", false)).unwrap();
    assert!(!inventory(&root).unwrap().warnings.is_empty());
}

#[test]
fn only_files_replaced_by_hand_can_be_accepted_as_they_are() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    adopt(&root, "Shop");
    let live = folder(&root, "Shop", true);
    let info = live.join("PluginInfo.json");
    let original = fs::read(&info).unwrap();
    let look = || inventory(&root).unwrap().plugins.remove(0);
    let acceptable = || review_local_files(&root, "Shop").is_ok();
    assert!(!look().files_changed);

    // Publishers often ship another DLL under the same version, and that blocks the start too.
    let mut other = dll();
    other.push(1);
    fs::write(live.join("Shop.dll"), other).unwrap();
    assert!(look().files_changed && look().warnings.len() == 1 && acceptable());
    assert!(mark_started(&root)
        .unwrap_err()
        .contains("open Shop in Server plugins and choose Use these files"));
    fs::write(live.join("Shop.dll"), dll()).unwrap();

    fs::write(&info, br#"{"Version":1.30}"#).unwrap();
    let changed = look();
    assert!(changed.files_changed && changed.warnings.len() == 1 && acceptable());

    fs::write(&info, b"{").unwrap();
    let broken = look();
    assert!(!broken.files_changed && !broken.warnings.is_empty() && !acceptable());
    fs::write(&info, original).unwrap();

    fs::create_dir_all(root.join(DISABLED)).unwrap();
    let off = folder(&root, "Shop", false);
    fs::rename(&live, &off).unwrap();
    let moved = look();
    assert!(!moved.files_changed && moved.warnings[0].contains("Move it back to Win64/ArkApi/Plugins") && !acceptable());

    // Moving it back would now mix two folders, so that advice must go.
    fs::create_dir(&live).unwrap();
    let both = inventory(&root).unwrap();
    assert!(both.warnings[0].contains("two copies of Shop"));
    assert!(both
        .plugins
        .iter()
        .all(|p| !p.files_changed && !p.warnings[0].contains("Move it back")));

    fs::remove_dir(&live).unwrap();
    fs::remove_dir_all(&off).unwrap();
    assert!(look().warnings[0].contains("folder is missing") && !look().files_changed);
}

#[test]
fn on_demand_data_size_separates_owned_files_from_local_data_and_rejects_links() {
    let root = fixture();
    plugin(&root, "Shop", "[]");
    let active = folder(&root, "Shop", true);
    fs::create_dir_all(active.join("data")).unwrap();
    fs::write(active.join("data").join("players.db"), vec![b'x'; 256]).unwrap();

    // Unmanaged plugin reports total bytes without inventing an owned/data split.
    let unmanaged = data_size(&root, "Shop", true).unwrap();
    assert!(unmanaged.total_bytes >= 256);
    assert_eq!(unmanaged.owned_bytes, None);
    assert_eq!(unmanaged.data_bytes, None);
    assert!(unmanaged.files >= 4);
    assert!(!unmanaged.truncated);

    // Managed plugin separates package-owned files from local settings and runtime data.
    adopt(&root, "Shop");
    let managed = data_size(&root, "Shop", true).unwrap();
    assert_eq!(managed.total_bytes, unmanaged.total_bytes);
    let owned = managed.owned_bytes.unwrap();
    let local_data = managed.data_bytes.unwrap();
    assert_eq!(owned + local_data, managed.total_bytes);
    assert!(local_data >= 256);

    // Disabled managed plugin measures cleanly from the private store.
    toggle(&root, "Shop", false).unwrap();
    let disabled = data_size(&root, "Shop", false).unwrap();
    assert_eq!(disabled.total_bytes, managed.total_bytes);
    assert_eq!(disabled.owned_bytes, Some(owned));
    assert_eq!(disabled.data_bytes, Some(local_data));

    // A link inside the folder is rejected instead of traversed.
    let outside: PathBuf = root.join("outside-target").components().collect();
    fs::create_dir_all(&outside).unwrap();
    let link: PathBuf = folder(&root, "Shop", false).join("linked-data").components().collect();
    #[cfg(windows)]
    assert!(paths::junction(&link, &outside));
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    assert!(data_size(&root, "Shop", false).unwrap_err().contains("link or junction"));
}

#[test]
fn package_and_disk_changelogs_are_extracted_bounded_and_never_fabricated() {
    let root = fixture();
    let plain = package(&root, &[]);
    assert_eq!(inspect_zip(&plain).unwrap().changelog, None);

    let with_notes = package(
        &root,
        &[
            ("Shop/CHANGES.txt", b"older summary"),
            ("Shop/CHANGELOG.md", b"# v2.1\r\n- Fixed shop prices\r\n"),
        ],
    );
    let parsed = inspect_zip(&with_notes).unwrap().changelog.unwrap();
    assert_eq!(parsed.file, "CHANGELOG.md");
    assert_eq!(parsed.text, "# v2.1\n- Fixed shop prices");
    assert!(!parsed.truncated);

    let big = vec![b'a'; 20_000];
    let oversized = package(&root, &[("Shop/CHANGELOG.md", &big)]);
    let truncated = inspect_zip(&oversized).unwrap().changelog.unwrap();
    assert!(truncated.truncated);
    assert!(truncated.text.len() <= MAX_CHANGELOG_DISPLAY);

    // Binary/invalid changelog inside a ZIP is skipped rather than fabricated or crashing inspection.
    let binary = package(&root, &[("Shop/CHANGELOG.txt", b"\0\xff\xfe")]);
    assert_eq!(inspect_zip(&binary).unwrap().changelog, None);

    // Installed plugin discovers changelog filename without reading it during inventory, and reads on demand.
    plugin(&root, "Shop", "[]");
    assert_eq!(inventory(&root).unwrap().plugins[0].changelog_file, None);
    assert_eq!(read_changelog(&root, "Shop", true).unwrap(), None);
    fs::write(folder(&root, "Shop", true).join("RELEASE_NOTES.txt"), b"v1.2 fixes").unwrap();
    assert_eq!(
        inventory(&root).unwrap().plugins[0].changelog_file.as_deref(),
        Some("RELEASE_NOTES.txt")
    );
    let disk = read_changelog(&root, "Shop", true).unwrap().unwrap();
    assert_eq!(disk.file, "RELEASE_NOTES.txt");
    assert_eq!(disk.text, "v1.2 fixes");
    assert!(!disk.truncated);
}

fn one_install(root: &Path, profiles: usize) -> (std::sync::Arc<crate::engine::Engine>, PathBuf) {
    let servers: Vec<_> = (0..profiles)
        .map(|i| config::Server {
            name: format!("Map {i}"),
            endpoint: format!("map{i}"),
            folder: root.join("install").to_string_lossy().into_owned(),
            ..config::Server::default()
        })
        .collect();
    let win64 = servers[0].win64();
    fs::create_dir_all(win64.join(ACTIVE)).unwrap();
    let engine = crate::engine::Engine::new(
        config::Config {
            servers,
            ..config::Config::default()
        },
        false,
    );
    engine.use_test_settings_target(&root.join("app").join("config.json"));
    (engine, win64)
}

#[test]
fn lifecycle_guard_needs_no_store_and_refuses_an_unfinished_change_untouched() {
    let root = fixture();
    assert!(lifecycle_guard(&root).unwrap().is_none());
    assert!(lifecycle_guard(&root.join("missing")).unwrap().is_none());
    assert!(!retained_store(&root).unwrap());
    assert!(!root.join(".hub-plugins.lock").exists(), "no store takes no lock");
    plugin(&root, "Shop", "[]");
    adopt(&root, "Shop");
    toggle(&root, "Shop", false).unwrap();
    let guard = lifecycle_guard(&root).unwrap().unwrap();
    assert_eq!(guard.managed, ["Shop"]);
    assert!(lock(&root).is_err(), "held for the whole operation");
    guard.rescan(&root).unwrap();
    // A disabled plugin that vanished during the operation is reported, never adopted or cleaned.
    let off = folder(&root, "Shop", false);
    let aside = root.join("aside");
    fs::rename(&off, &aside).unwrap();
    assert!(guard.rescan(&root).is_err());
    fs::rename(&aside, &off).unwrap();
    guard.rescan(&root).unwrap();
    drop(guard);
    assert!(retained_store(&root).unwrap());
    fs::write(root.join(JOURNAL), b"interrupted").unwrap();
    assert!(lifecycle_guard(&root).unwrap_err().contains("unfinished plugin change"));
    assert!(retained_store(&root).is_err());
    assert_eq!(fs::read(root.join(JOURNAL)).unwrap(), b"interrupted");
    drop(lock(&root).expect("a refusal releases the installation"));
}

fn removed_with_data(root: &Path) {
    plugin(root, "Shop", "[]");
    adopt(root, "Shop");
    let live = folder(root, "Shop", true);
    fs::create_dir(live.join("data")).unwrap();
    fs::write(live.join("data").join("players.db"), b"progress").unwrap();
    // Only a removed plugin has retained data. An installed one is refused before any write.
    let refused = export_retained(root, "Shop", &std::env::temp_dir()).unwrap_err();
    assert!(refused.contains("removed plugin"), "{refused}");
    run(root, Action::Remove { name: "Shop".into() }).unwrap();
}

#[test]
fn retained_exports_must_survive_removal_of_the_installation() {
    let install = paths::TestDir::new("export-install");
    let root = install.join("ShooterGame/Binaries/Win64");
    fs::create_dir_all(root.join(ACTIVE)).unwrap();
    removed_with_data(&root);
    assert!(export_retained(&root, "Shop", &install).unwrap_err().contains("outside"));
    let taken = install.join("taken");
    private::create_new(&taken).unwrap();
    assert!(private::create_new(&taken).is_err());
    assert!(taken.is_dir());
}

#[test]
fn cleanup_requires_a_matching_external_export_and_survives_commit_interruptions() {
    for step in [0, 1, 4, 5, 11, 12] {
        let root = fixture();
        let out = paths::TestDir::new("hub-cleanup-export");
        fs::create_dir_all(&*out).unwrap();
        removed_with_data(&root);
        let snapshot = transaction::stage(&root, &manifest(&root).unwrap().managed["Shop"].backup.as_ref().unwrap().id)
            .unwrap()
            .join("snapshot");
        let export = export_retained(&root, "Shop", &out).unwrap().folder;
        let file = export.join("data/players.db");
        let action = Action::DeleteRetained {
            name: "Shop".into(),
            export,
        };
        fs::write(&file, b"changed").unwrap();
        assert!(run(&root, action.clone()).unwrap_err().contains("does not match"));
        assert!(snapshot.exists());
        fs::write(&file, b"progress").unwrap();
        if step == 0 {
            run(&root, action).unwrap();
        } else {
            transaction::INTERRUPT.with(|p| p.set(step));
            assert!(std::panic::catch_unwind(|| run(&root, action)).is_err());
            recover(&root).unwrap();
        }
        let kept = matches!(step, 1 | 4);
        assert_eq!(snapshot.exists(), kept);
        assert_eq!(manifest(&root).unwrap().managed.contains_key("Shop"), kept);
        assert_eq!(fs::read(&file).unwrap(), b"progress");
        assert!(!root.join(JOURNAL).exists());
    }
}

#[test]
fn retained_data_exports_verified_to_a_new_private_folder_and_changes_nothing() {
    let root = fixture();
    let out = paths::TestDir::new("hub-plugin-export");
    fs::create_dir_all(&*out).unwrap();
    removed_with_data(&root);
    let before = fs::read(root.join(MANIFEST)).unwrap();
    let inside = export_retained(&root, "Shop", &root.join(ACTIVE)).unwrap_err();
    assert!(inside.contains("outside"), "{inside}");
    assert!(export_retained(&root, "Shop", &out.join("missing")).is_err());
    assert!(export_retained(&root, "Other", &out).is_err());
    fs::write(root.join(JOURNAL), b"interrupted").unwrap();
    let pending = export_retained(&root, "Shop", &out).unwrap_err();
    assert!(pending.contains("unfinished plugin change"), "{pending}");
    assert_eq!(fs::read(root.join(JOURNAL)).unwrap(), b"interrupted");
    fs::remove_file(root.join(JOURNAL)).unwrap();
    assert!(fs::read_dir(&*out).unwrap().next().is_none(), "a refusal creates nothing");
    assert!(fs::read_dir(root.join(ACTIVE)).unwrap().next().is_none());

    let done = export_retained(&root, "Shop", &out).unwrap();
    let leaf = done.folder.file_name().unwrap().to_str().unwrap();
    assert!(
        done.folder.starts_with(fs::canonicalize(&*out).unwrap()) && leaf.starts_with("Shop-plugin-export-"),
        "{leaf}"
    );
    assert_eq!(fs::read(done.folder.join("data").join("players.db")).unwrap(), b"progress");
    assert_eq!(fs::read(done.folder.join("Shop.dll")).unwrap(), dll());
    assert!(done.files >= 4 && done.bytes > 8);
    private::verify(&done.folder).unwrap();
    // The store keeps its manifest and rollback data, and the lock is released.
    assert_eq!(fs::read(root.join(MANIFEST)).unwrap(), before);
    run(&root, Action::Rollback { name: "Shop".into() }).unwrap();
    assert_eq!(
        fs::read(folder(&root, "Shop", true).join("data").join("players.db")).unwrap(),
        b"progress"
    );
    assert_eq!(fs::read(done.folder.join("data").join("players.db")).unwrap(), b"progress");
}

#[test]
fn a_changed_or_linked_recovery_copy_is_never_reported_as_exported() {
    let root = fixture();
    let out = paths::TestDir::new("hub-plugin-export-refused");
    for leaf in ["changed", "linked"] {
        fs::create_dir_all(out.join(leaf)).unwrap();
    }
    removed_with_data(&root);
    let before = fs::read(root.join(MANIFEST)).unwrap();
    let id = manifest(&root).unwrap().managed["Shop"].backup.as_ref().unwrap().id.clone();
    let snapshot = transaction::stage(&root, &id).unwrap().join("snapshot");
    let config = snapshot.join("config.json");
    let original = fs::read(&config).unwrap();
    fs::write(&config, b"{}").unwrap();
    let changed = export_retained(&root, "Shop", &out.join("changed")).unwrap_err();
    assert!(changed.contains("fingerprint") && changed.contains("unverified"), "{changed}");
    // A failed copy never takes the final name.
    for entry in fs::read_dir(out.join("changed")).unwrap() {
        assert!(entry.unwrap().file_name().to_string_lossy().ends_with("-incomplete"));
    }
    fs::write(&config, &original).unwrap();

    let outside: PathBuf = root.join("outside-target").components().collect();
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("keep.txt"), b"keep").unwrap();
    let link: PathBuf = snapshot.join("linked-data").components().collect();
    #[cfg(windows)]
    assert!(paths::junction(&link, &outside));
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    let linked = export_retained(&root, "Shop", &out.join("linked")).unwrap_err();
    assert!(linked.contains("link or junction"), "{linked}");
    // Neither refusal followed the link, changed the store or kept the installation reserved.
    assert_eq!(fs::read(outside.join("keep.txt")).unwrap(), b"keep");
    assert_eq!(fs::read(&config).unwrap(), original);
    assert_eq!(fs::read(root.join(MANIFEST)).unwrap(), before);
    drop(lock(&root).expect("a refusal releases the installation"));
}

#[test]
fn a_folder_move_waits_for_plugin_repair_then_keeps_the_store_readable() {
    let root = paths::TestDir::new("hub-plugin-move");
    let (engine, win64) = one_install(&root, 1);
    plugin(&win64, "Shop", "[]");
    adopt(&win64, "Shop");
    toggle(&win64, "Shop", false).unwrap();
    let before = fs::read(win64.join(MANIFEST)).unwrap();
    let target = root.join("moved");
    fs::write(win64.join(JOURNAL), b"interrupted").unwrap();
    let refused = engine.move_folder(0, &target.to_string_lossy()).unwrap_err();
    assert!(refused.contains("unfinished plugin change"), "{refused}");
    assert!(win64.join(JOURNAL).exists() && !target.exists());
    fs::remove_file(win64.join(JOURNAL)).unwrap();
    // Also proves the installation lock is released before the rename.
    engine.move_folder(0, &target.to_string_lossy()).unwrap();
    let moved = engine.server(0).unwrap().win64();
    assert!(moved.starts_with(&target) && !win64.exists());
    assert_eq!(fs::read(moved.join(MANIFEST)).unwrap(), before);
    let inv = inventory(&moved).unwrap();
    assert!(inv.plugins.len() == 1 && inv.plugins[0].managed && !inv.plugins[0].enabled);
    assert_eq!(lifecycle_guard(&moved).unwrap().unwrap().managed, ["Shop"]);
}

#[test]
fn the_last_profile_cannot_leave_an_unfinished_change_and_deletion_never_takes_plugin_data() {
    let root = paths::TestDir::new("hub-plugin-last-profile");
    let (engine, win64) = one_install(&root, 2);
    plugin(&win64, "Shop", "[]");
    adopt(&win64, "Shop");
    toggle(&win64, "Shop", false).unwrap();
    let data = folder(&win64, "Shop", false).join("players.db");
    fs::write(&data, b"progress").unwrap();
    fs::write(win64.join(JOURNAL), b"interrupted").unwrap();
    // A sibling can still repair the change, so only the last profile is refused.
    assert_eq!(engine.remove_profile_by_endpoint("map1"), Ok(1));
    let refused = engine.remove_profile_by_endpoint("map0").unwrap_err();
    assert!(refused.contains("unfinished plugin change"), "{refused}");
    assert!(engine.prepare_install_deletion_by_endpoint("map0").is_err());
    assert_eq!(engine.config().servers.len(), 1);
    assert_eq!(fs::read(win64.join(JOURNAL)).unwrap(), b"interrupted");
    fs::remove_file(win64.join(JOURNAL)).unwrap();
    let refused = engine.prepare_install_deletion_by_endpoint("map0").err().unwrap();
    assert!(refused.contains("managed plugin"), "{refused}");
    assert_eq!(engine.remove_profile_by_endpoint("map0"), Ok(0));
    assert!(engine.config().servers.is_empty());
    assert_eq!(fs::read(&data).unwrap(), b"progress");
    assert_eq!(lifecycle_guard(&win64).unwrap().unwrap().managed, ["Shop"]);
}
