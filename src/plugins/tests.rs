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
    let error = run(&root, Action::Adopt { name: "Shop".into() }).unwrap_err();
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
    assert!(inv.plugins[0].warnings[0].contains("extension"));
    assert!(run(&root, Action::Adopt { name: "Shop.old".into() }).is_err());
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
    fs::write(folder(&root, "Shop", true).join("Shop.dll.ArkApi"), dll()).unwrap();
    assert!(mark_started(&root).is_err());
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
    assert!(update(&[("Shop/README.md", b"publisher")]).unwrap_err().contains("local file"));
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
    let action = Action::Adopt { name: "Shop".into() };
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
    assert!(run(&root, Action::Adopt { name: "Shop".into() }).is_err());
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
fn adopt(root: &Path, name: &str) {
    run(root, Action::Adopt { name: name.into() }).unwrap();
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
    let path = root.join("update.zip");
    let mut writer = zip::ZipWriter::new(File::create(&path).unwrap());
    let data = dll();
    let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let files: [(&str, &[u8]); 3] = [
        ("Shop/Shop.dll", &data),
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
#[test]
fn adoption_recovery_never_replaces_the_original_folder() {
    for step in [1, 4, 5] {
        let root = fixture();
        plugin(&root, "Shop", "[]");
        let live = folder(&root, "Shop", true);
        let id = root_id(&live).unwrap();
        transaction::INTERRUPT.with(|p| p.set(step));
        assert!(std::panic::catch_unwind(|| adopt(&root, "Shop")).is_err());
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
            assert!(inventory(&root).unwrap().plugins[0].rollback_note.contains("only config.json"));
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
    fs::write(path.join("Shop.dll.ArkApi"), dll()).unwrap();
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
