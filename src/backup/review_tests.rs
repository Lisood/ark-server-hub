use super::*;

#[test]
fn portable_ini_keeps_game_settings_and_repeatable_classes_but_filters_mod_credentials() {
    let game = concat!(
        "PassiveTameIntervalMultiplier=0.75\nHotkey=Ctrl+F2\nKeybind=LeftShift\nTokenDropRate=2\n",
        "[/script/shootergame.shootergamemode]\n",
        "ConfigOverrideItemCraftingCosts=(ItemClassString=\"PrimalItem_Token_C\")\n",
        "+ConfigOverrideItemCraftingCosts=(ItemClassString=\"Blueprint'/Game/Items/Secret.Secret'\",",
        "BaseCraftingResourceRequirements=((ResourceItemTypeString=\"/Game/Token.Token_C\")))\n",
        "ConfigOverrideSupplyCrateItems=(SupplyCrateClassString=\"/Game/Secret.Secret_C\",",
        "ItemClassStrings=(\"/Game/Token.Token_C\",\"Blueprint'/Game/Secret.Secret'\"))\n",
    );
    let sensitive = concat!(
        "UnknownModSecret=private\nModWebhook=https://example.org/opaque\nServerPassword=private\n",
        "Custom_API_Key=private\nAdminListURL=https://example.org/opaque\n; AdminListUrl=https://example.org/private\n",
        "Link=https://user:pass@example.org/\nLink=https://example.org/?auth=private\n",
        "Hotkey=https://example.org/?token=private\n",
        "ConfigOverrideItemCraftingCosts=(ItemClassString=\"Token_C\",AccessToken=\"private\")\n",
    );
    assert_eq!(
        portable_ini(format!("{game}{sensitive}").as_bytes(), None).unwrap(),
        game.as_bytes()
    );
}

#[test]
fn restoring_mod_credentials_keeps_global_and_repeated_values_under_their_own_headers() {
    let local = "ApiKey=one\rApiKey=two\r\n[Mods]\nSecret=old\n[MODS]\nSecret=new\n[Local]\nToken=abc\nToken=def\n";
    let clean = "Day=1\n[Mods]\nRate=3\n[Other]\nValue=2";
    let restored = with_local_credentials(clean, local);
    assert_eq!(
        restored,
        "Day=1\nApiKey=one\nApiKey=two\n[Mods]\nRate=3\nSecret=old\nSecret=new\n[Other]\nValue=2\n[Local]\nToken=abc\nToken=def\n"
    );
    assert!(!restored.contains("[]"));
}

#[test]
fn portable_ini_preserves_only_the_local_password_across_mixed_line_endings() {
    let root = crate::paths::TestDir::new("restore-mixed-endings");
    fs::create_dir_all(&*root).unwrap();
    let path = root.join("GameUserSettings.ini");
    fs::write(&path, "[ServerSettings]\r\nDay=1\rServerPassword=local\rSpeed=2\n").unwrap();
    let bytes = b"[ServerSettings]\rDay=3\rServerPassword=foreign\r\nSpeed=4\n";
    let portable = portable_ini(bytes, None).unwrap();
    assert!(!String::from_utf8_lossy(&portable).contains("foreign"));
    let restored = String::from_utf8(portable_ini(bytes, Some(&path)).unwrap()).unwrap();
    assert!(!restored.contains("foreign"));
    for (key, value) in [("Day", "3"), ("ServerPassword", "local"), ("Speed", "4")] {
        assert_eq!(crate::ini::get(&restored, "ServerSettings", key).as_deref(), Some(value));
    }
}

#[test]
fn every_spelling_of_the_undo_file_is_kept_out_of_a_restore() {
    for name in [
        "last-restore-undo.zip",
        "LAST-RESTORE-UNDO.ZIP",
        "Last-Restore-Undo.zip.",
        "last-restore-undo.zip ",
        "./last-restore-undo.zip",
    ] {
        assert!(is_undo_name(name), "{name}");
        assert!(!would_restore(name, &Pick::Everything), "{name}");
    }
    assert!(!is_undo_name("sub/last-restore-undo.zip"));
    assert!(!is_undo_name("Map.ark"));
}

#[test]
fn a_crafted_backup_cannot_replace_the_undo_file() {
    let dir = scratch("undo-case");
    let backup = dir.join("Map_01.01.2026_00.00.00.zip");
    zip_of(
        &backup,
        [("LAST-RESTORE-UNDO.ZIP", b"data"), ("Map.ark", b"data")],
        None,
        zip_options(),
    );
    let saves = dir.join("saves");
    let targets = Targets {
        map: "Map".into(),
        save_games: dir.join("sg"),
        saves: saves.clone(),
        ini: dir.join("ini"),
        cluster: dir.join("cl"),
        cluster_id: "abc".into(),
        owner: String::new(),
        others: None,
    };
    assert_eq!(restore(&backup, &targets, &Pick::Everything).unwrap(), 1);
    assert_eq!(
        fs::read_dir(&saves)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().eq_ignore_ascii_case(UNDO_FILE))
            .count(),
        0,
        "a crafted undo stays out of the saves"
    );
    let undo = fs::read(targets.undo_file()).unwrap();
    assert_ne!(undo, b"data", "the real undo file, not the crafted one, is what's left");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn an_empty_world_is_not_a_backup() {
    let dir = scratch("empty-world");
    let saves = dir.join("saves");
    fs::create_dir_all(&saves).unwrap();
    fs::write(saves.join("Map.ark"), b"").unwrap();
    assert!(create(&saves, &dir.join("out"), false, &only_world("Map")).is_err());
    // A folder without the world in it says where it looked and what to check.
    fs::remove_file(saves.join("Map.ark")).unwrap();
    let why = create(&saves, &dir.join("out"), false, &only_world("Map")).unwrap_err().to_string();
    assert!(
        why.contains("Map.ark, was not found or is empty in ") && why.contains("save folder"),
        "{why}"
    );
    assert!(list(&dir.join("out")).is_empty());
    fs::write(saves.join("Map.ark"), b"world").unwrap();
    assert!(create(&saves, &dir.join("out"), false, &only_world("Map")).is_ok());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_save_folder_that_is_not_there_is_named_and_not_made() {
    let dir = scratch("no-saves");
    let saves = dir.join("Saved").join("Map");
    // With no backup folder chosen the backups go in the save folder itself.
    for out in [saves.clone(), saves.join("backups"), dir.join("out")] {
        for everything in [false, true] {
            let error = create_made(&saves, &out, false, &only_world("Map"), everything).err().unwrap();
            let why = error.to_string();
            assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
            assert!(why.contains(&saves.display().to_string()) && why.contains("isn't there"), "{why}");
            assert!(why.contains("map and save folder") && !why.contains("os error"), "{why}");
            assert!(!saves.exists(), "a wrong map's folder must not appear because of a backup");
        }
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_cluster_folder_that_is_missing_is_fine_but_a_file_in_its_place_is_not() {
    let dir = scratch("cluster");
    let saves = dir.join("saves");
    fs::create_dir_all(&saves).unwrap();
    fs::write(saves.join("Map.ark"), b"world").unwrap();
    let mut what = only_world("Map");
    what.cluster = Some(("c1".into(), dir.join("nobody-yet")));
    assert!(create(&saves, &dir.join("out"), false, &what).unwrap().1.is_empty());
    fs::write(dir.join("not-a-folder"), b"x").unwrap();
    what.cluster = Some(("c1".into(), dir.join("not-a-folder")));
    let failed = create(&saves, &dir.join("out"), false, &what).unwrap().1;
    assert!(
        failed.len() == 1 && failed[0].starts_with("clusters/c1/: ") && failed[0].len() > "clusters/c1/: ".len(),
        "with the OS error: {failed:?}"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn settings_backups_in_the_same_second_are_all_kept_and_the_new_one_survives_pruning() {
    let dir = scratch("settings-same-second");
    fs::write(dir.join("Game.ini"), b"[A]").unwrap();
    let files = [("Game.ini", dir.join("Game.ini"))];
    let out = dir.join("out");
    let made: Vec<PathBuf> = (0..3).map(|_| create_settings(&files, &out, 10).unwrap().unwrap()).collect();
    assert_eq!(made.iter().collect::<HashSet<_>>().len(), 3);
    assert_eq!(list_settings(&out).len(), 3);
    // A name from the future, as after the clock moved back, must not push out the new backup.
    let future = out.join(settings_name(Local::now() + Duration::days(2)));
    fs::write(&future, b"x").unwrap();
    let newest = create_settings(&files, &out, 1).unwrap().unwrap();
    assert!(newest.exists(), "the backup just made is never pruned");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn changing_the_backup_folder_takes_settings_and_player_backups_along() {
    let dir = scratch("move-subfolders");
    let (from, to) = (dir.join("from"), dir.join("to"));
    fs::create_dir_all(from.join(SETTINGS_FOLDER)).unwrap();
    fs::create_dir_all(from.join(PLAYER_FOLDER)).unwrap();
    fs::write(from.join("Map_01.01.2026_00.00.00.zip"), b"w").unwrap();
    fs::write(from.join(SETTINGS_FOLDER).join(settings_name(Local::now())), b"s").unwrap();
    fs::write(from.join(PLAYER_FOLDER).join("connect-20260101000000-Bob-abc123.zip"), b"p").unwrap();
    assert_eq!(move_all(&from, &to).unwrap(), 3);
    assert_eq!(list_settings(&to.join(SETTINGS_FOLDER)).len(), 1);
    assert_eq!(list_players(&to.join(PLAYER_FOLDER)).len(), 1);
    assert!(list_settings(&from.join(SETTINGS_FOLDER)).is_empty() && list_players(&from.join(PLAYER_FOLDER)).is_empty());
    let _ = fs::remove_dir_all(dir);
}

/// Where a server in `root` keeps its files, laid out as the game does.
fn layout(root: &Path, map: &str) -> Targets {
    let saved = root.join("ShooterGame").join("Saved");
    Targets {
        map: map.into(),
        save_games: saved.join("SaveGames"),
        saves: saved.join("SavedArks").join(map),
        ini: saved.join("Config").join("WindowsServer"),
        cluster: root.join("clusters"),
        cluster_id: "abc".into(),
        owner: "one".into(),
        others: None,
    }
}

/// A backup holding these files.
fn backup_of(dir: &Path, files: &[(&str, &str)]) -> PathBuf {
    let backup = dir.join("Map_01.01.2026_00.00.00.zip");
    zip_of(&backup, files.iter().copied(), None, zip_options());
    backup
}

/// Changes a byte of the stored `text`, which only its checksum gives away.
fn damage(zip: &Path, text: &str) {
    let mut bytes = fs::read(zip).unwrap();
    let at = bytes.windows(text.len()).position(|w| w == text.as_bytes()).unwrap();
    bytes[at] ^= 1;
    fs::write(zip, bytes).unwrap();
}

#[test]
fn a_failed_restore_keeps_the_undo_of_the_one_before_it() {
    let root = crate::paths::TestDir::new("failed-restore-undo");
    let targets = layout(&root.join("server"), "Map");
    fs::create_dir_all(&targets.saves).unwrap();
    let (one, two) = (targets.saves.join("1.arkprofile"), targets.saves.join("2.arkprofile"));
    let stored = zip_options()
        .compression_method(zip::CompressionMethod::Stored)
        .compression_level(None);
    let zip = root.join("Map_01.01.2026_00.00.00.zip");
    let big = "x".repeat(10_000);
    let files = [("1.arkprofile", "older one"), ("2.arkprofile", "older two"), ("3.arkprofile", &big)];
    zip_of(&zip, files, None, stored);
    let good = fs::read(&zip).unwrap();
    // Damaged inside, in the file asked for or in a later one, or no room on the drive.
    for (case, pick) in [
        ("first", Pick::One("1.arkprofile".into())),
        ("last", Pick::Profiles),
        ("room", Pick::One("3.arkprofile".into())),
    ] {
        fs::write(&zip, &good).unwrap();
        fs::write(&one, "newest one").unwrap();
        fs::write(&two, "newest two").unwrap();
        assert_eq!(restore(&zip, &targets, &Pick::One("1.arkprofile".into())).unwrap(), 1);
        fs::write(targets.queue_note(), "waiting").unwrap();
        let undo = fs::read(targets.undo_file()).unwrap();
        match case {
            "first" => damage(&zip, "older one"),
            "last" => damage(&zip, "older two"),
            _ => FREE.set(Some(3)),
        }
        let error = restore(&zip, &targets, &pick).unwrap_err().to_string();
        let why = if case == "room" {
            "enough free space"
        } else {
            "This backup is damaged"
        };
        assert!(error.contains(why), "{case}: {error}");
        assert_eq!(fs::read(targets.undo_file()).unwrap(), undo, "{case}");
        assert_eq!(fs::read_to_string(targets.queue_note()).unwrap(), "waiting", "{case}");
        assert_eq!(fs::read_to_string(&one).unwrap(), "older one", "{case}: nothing was replaced");
        assert_eq!(fs::read_to_string(&two).unwrap(), "newest two", "{case}: nothing was replaced");
        assert!(!targets.undo_file().with_extension("part").exists(), "{case}");
        undo_restore(&targets).unwrap();
        assert_eq!(fs::read_to_string(&one).unwrap(), "newest one", "{case}");
        // With no restore before it, a failed one leaves nothing to undo.
        assert!(restore(&zip, &targets, &pick).is_err());
        assert!(targets.found_undo().is_none(), "{case}");
        FREE.set(None);
    }
    // One that works takes its place.
    fs::write(&zip, &good).unwrap();
    fs::write(&two, "newest two").unwrap();
    assert_eq!(restore(&zip, &targets, &Pick::Profiles).unwrap(), 3);
    // It fits once the undo it takes the place of is gone.
    FREE.set(Some(9_990));
    assert_eq!(restore(&zip, &targets, &Pick::Profiles).unwrap(), 3);
    FREE.set(None);
    assert!(!targets.queue_note().exists());
    undo_restore(&targets).unwrap();
    assert_eq!(fs::read_to_string(&two).unwrap(), "older two");
}

#[test]
fn undo_preserves_old_cluster_files_even_when_cluster_lives_in_saved() {
    let dir = scratch("d09-undo-saved");
    let mut targets = layout(&dir, "Map");
    targets.cluster = targets.saved().to_path_buf();
    let cluster = targets.cluster.join("clusters").join("abc");
    fs::create_dir_all(&cluster).unwrap();
    fs::write(cluster.join("existing"), "original").unwrap();
    let archive = backup_of(&dir, &[("clusters/abc/existing", "replacement"), ("clusters/abc/new", "restored")]);
    assert_eq!(restore(&archive, &targets, &Pick::Cluster).unwrap(), 2);
    fs::write(cluster.join("existing"), "activity after restore").unwrap();
    let changed = Targets {
        cluster_id: "new-cluster".into(),
        ..targets
    };
    assert!(undo_restore(&changed).is_err());
    assert_eq!(fs::read_to_string(cluster.join("existing")).unwrap(), "activity after restore");
    assert_eq!(fs::read_to_string(cluster.join("new")).unwrap(), "restored");
    assert!(can_undo(&changed));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn archive_owner_controls_default_restore_even_for_same_map() {
    let dir = scratch("d10-owner");
    let a = layout(&dir.join("a"), "Map");
    let b = Targets {
        owner: "second".into(),
        ..layout(&dir.join("b"), "Map")
    };
    for (targets, contents) in [(&a, "a world"), (&b, "b world")] {
        fs::create_dir_all(&targets.saves).unwrap();
        fs::write(targets.saves.join("Map.ark"), contents).unwrap();
    }
    let archive = create_made_owned(&a.saves, &dir.join("shared"), false, &only_world("Map"), false, &a.owner)
        .unwrap()
        .path;
    let made_by_b = create_made_owned(&b.saves, &dir.join("shared"), false, &only_world("Map"), false, &b.owner)
        .unwrap()
        .path;
    assert_eq!(
        prune_simple_owned(&dir.join("shared"), "Map", 1, &made_by_b, Some(&b.owner)).unwrap(),
        0
    );
    assert!(
        archive.is_file(),
        "its former owner need not still be using the folder to protect its archive"
    );
    assert_eq!(archive_owner(&archive).unwrap().as_deref(), Some(a.owner.as_str()));
    assert_eq!(
        restore_owned(&archive, &b, &Pick::World, false).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    let legacy = backup_of(&dir, &[("Map.ark", "legacy")]);
    assert_eq!(
        restore_owned(&legacy, &b, &Pick::World, false).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(fs::read_to_string(b.saves.join("Map.ark")).unwrap(), "b world");
    assert!(!can_undo(&b));
    assert_eq!(restore_owned(&archive, &b, &Pick::World, true).unwrap(), 1);
    assert_eq!(fs::read_to_string(b.saves.join("Map.ark")).unwrap(), "a world");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_bad_source_subfolder_blocks_the_whole_backup_move() {
    let dir = scratch("d11-move-read");
    let from = dir.join("from");
    let to = dir.join("to");
    fs::create_dir(&from).unwrap();
    let world = backup_of(&from, &[("Map.ark", "world")]);
    fs::write(from.join(PLAYER_FOLDER), "not a directory").unwrap();
    assert!(move_all(&from, &to).is_err());
    assert!(world.is_file());
    assert!(!to.exists());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn secret_envelope_undo_note_survives_a_new_restore() {
    let dir = scratch("foreign-undo");
    let targets = layout(&dir.join("server"), "Map");
    let archive = backup_of(&dir, &[("Map.ark", "backup world")]);
    fs::create_dir_all(&targets.saves).unwrap();
    fs::write(targets.saves.join("Map.ark"), "current world").unwrap();
    let note = targets.queue_note();
    let raw = crate::secure::linux_secret_fixture("queued_edits");
    fs::write(&note, &raw).unwrap();
    assert!(restore(&archive, &targets, &Pick::World).is_err());
    assert_eq!(fs::read(note).unwrap(), raw.as_bytes());
    assert_eq!(fs::read_to_string(targets.saves.join("Map.ark")).unwrap(), "current world");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn secret_envelope_destination_note_survives_a_backup_move() {
    let dir = scratch("foreign-note-move");
    let from = dir.join("from");
    let to = dir.join("to");
    let name = "ConfigBackup_2026-01-01_00-00-00.zip";
    let source = from.join(SETTINGS_FOLDER).join(name);
    let destination = to.join(SETTINGS_FOLDER).join(name);
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    fs::create_dir_all(destination.parent().unwrap()).unwrap();
    fs::write(&source, "settings backup").unwrap();
    let note = settings_queue_note(&destination);
    let raw = crate::secure::linux_secret_fixture("queued_edits");
    fs::write(&note, &raw).unwrap();
    assert!(move_all(&from, &to).is_err());
    assert_eq!(fs::read(&note).unwrap(), raw.as_bytes());
    assert!(source.is_file());
    assert!(!destination.exists());
    fs::write(settings_queue_note(&source), "a different note").unwrap();
    assert!(move_all(&from, &to).is_err());
    assert_eq!(fs::read(&note).unwrap(), raw.as_bytes());
    assert!(source.is_file());
    assert!(!destination.exists());
    fs::write(settings_queue_note(&source), &raw).unwrap();
    assert_eq!(move_all(&from, &to).unwrap(), 1);
    assert_eq!(fs::read(&note).unwrap(), raw.as_bytes());
    assert!(!source.exists());
    assert!(destination.is_file());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn restore_checks_every_selected_save_before_changing_files_undo_or_queued_edits() {
    let root = crate::paths::TestDir::new("restore-save-validation");
    let targets = layout(&root.join("server"), "Map");
    fs::create_dir_all(&targets.saves).unwrap();
    fs::write(targets.undo_file(), b"previous undo").unwrap();
    fs::write(targets.queue_note(), b"waiting").unwrap();
    let settings = ("Game.ini", "");
    for (name, pick) in [
        ("Map.ark", Pick::World),
        ("1.arkprofile", Pick::Profiles),
        ("1.profilebak", Pick::One("1.arkprofile".into())),
        ("1.arktribe", Pick::Tribes),
        ("1.tribebak", Pick::Players),
        ("1.arktributetribe", Pick::Tributes),
    ] {
        let path = targets.saves.join(name);
        fs::write(&path, b"played").unwrap();
        let zip = backup_of(&root, &[settings, (name, "")]);
        for mode in [pick, Pick::Everything] {
            let error = restore_owned_with(&zip, &targets, &mode, true, |_, _| panic!("must not change queued edits")).unwrap_err();
            assert!(error.to_string().contains("empty save"), "{error}");
            assert_eq!(fs::read(&path).unwrap(), b"played");
            assert_eq!(fs::read(targets.undo_file()).unwrap(), b"previous undo");
            assert_eq!(fs::read(targets.queue_note()).unwrap(), b"waiting");
        }
    }
    for entries in [
        [("GameUserSettings.ini", "first"), ("UserGameSettings.ini", "second")],
        [("first", "content"), ("first/next", "other")],
    ] {
        let zip = backup_of(&root, &entries);
        assert!(restore(&zip, &targets, &Pick::Everything).is_err());
        assert_eq!(fs::read(targets.undo_file()).unwrap(), b"previous undo");
    }
    fs::remove_file(targets.queue_note()).unwrap();
    assert_eq!(restore(&backup_of(&root, &[settings]), &targets, &Pick::Settings).unwrap(), 1);
    assert_eq!(fs::metadata(targets.ini.join("Game.ini")).unwrap().len(), 0);
}

#[test]
fn an_empty_profile_marks_the_backup_incomplete_and_is_not_stored() {
    let root = crate::paths::TestDir::new("backup-profile-validation");
    let saves = root.join("saves");
    fs::create_dir_all(&saves).unwrap();
    fs::write(saves.join("Map.ark"), "world").unwrap();
    fs::write(saves.join("1.arkprofile"), "").unwrap();
    let what = Contents {
        before_update: None,
        advanced: true,
        profiles: true,
        ..only_world("Map")
    };
    let (zip, failed) = create(&saves, &root.join("out"), false, &what).unwrap();
    assert!(failed.iter().any(|why| why.contains("1.arkprofile")));
    assert!(open_zip(&zip).unwrap().index_for_name("1.arkprofile").is_none());
}

#[test]
fn world_only_requires_the_nonempty_expected_top_level_world() {
    let dir = scratch("d12-world-only");
    let targets = layout(&dir.join("server"), "Map");
    let decoys = [
        ("SaveGames/Map.ark", "mod"),
        ("clusters/abc/Map.ark", "transfer"),
        ("OtherMap.ark", "elsewhere"),
    ];
    let archive = backup_of(&dir, &decoys);
    assert!(restore(&archive, &targets, &Pick::World).is_err());
    assert!(!can_undo(&targets));
    assert!(!targets.saves.exists() && !targets.save_games.exists() && !targets.cluster.exists());
    let entries = decoys.into_iter().chain([("Map.ark", "right world")]).collect::<Vec<_>>();
    let archive = backup_of(&dir, &entries);
    assert_eq!(restore(&archive, &targets, &Pick::World).unwrap(), 1);
    assert_eq!(fs::read_to_string(targets.saves.join("Map.ark")).unwrap(), "right world");
    assert!(!targets.saves.join("OtherMap.ark").exists() && !targets.save_games.exists() && !targets.cluster.exists());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn undo_puts_files_back_in_its_own_server_after_a_copy_or_a_move() {
    let dir = scratch("undo-owner");
    let backup = backup_of(&dir, &[("Map.ark", "backup")]);
    let (one, two, moved) = (dir.join("one"), dir.join("two"), dir.join("moved"));
    fs::create_dir_all(&layout(&one, "Map").saves).unwrap();
    fs::write(layout(&one, "Map").saves.join("Map.ark"), "played").unwrap();
    assert_eq!(restore(&backup, &layout(&one, "Map"), &Pick::Everything).unwrap(), 1);
    // A copy of the server, with an id of its own, takes the undo along with everything else.
    copy_tree(&one, &two);
    assert!(
        undo_restore(&Targets {
            owner: "copy".into(),
            ..layout(&two, "Map")
        })
        .is_err(),
        "the copy didn't make that restore"
    );
    assert_eq!(
        fs::read_to_string(layout(&one, "Map").saves.join("Map.ark")).unwrap(),
        "backup",
        "the original is left alone"
    );
    fs::rename(&one, &moved).unwrap();
    undo_restore(&layout(&moved, "Map")).unwrap();
    assert_eq!(
        fs::read_to_string(layout(&moved, "Map").saves.join("Map.ark")).unwrap(),
        "played",
        "a moved server is put back where it is now"
    );
    assert!(!one.exists(), "and nothing comes back where it was");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn undo_follows_a_setup_restore_that_changed_the_map() {
    let dir = scratch("undo-map");
    let server = dir.join("server");
    let (island, center) = (layout(&server, "Island"), layout(&server, "Center"));
    let staged = |targets: &Targets| targets.staged_settings();
    // An older restore, made while the server ran Center.
    fs::create_dir_all(&center.saves).unwrap();
    fs::write(center.saves.join("Center.ark"), "played").unwrap();
    fs::create_dir_all(dir.join("older")).unwrap();
    restore(
        &backup_of(&dir.join("older"), &[("Center.ark", "older backup")]),
        &center,
        &Pick::Everything,
    )
    .unwrap();
    // On Island, today's settings are staged and the backup's, which choose Center, come back.
    fs::create_dir_all(&island.saves).unwrap();
    fs::write(staged(&island), "today, on Island").unwrap();
    assert_eq!(
        restore(&backup_of(&dir, &[(SETTINGS_FILE, "Center")]), &island, &Pick::ServerSetup).unwrap(),
        1
    );
    fs::remove_file(staged(&island)).unwrap();
    assert!(can_undo(&center));
    undo_restore(&center).unwrap();
    assert_eq!(
        fs::read_to_string(staged(&center)).unwrap(),
        "today, on Island",
        "this restore is undone, where its settings are applied from"
    );
    assert_eq!(
        fs::read_to_string(center.saves.join("Center.ark")).unwrap(),
        "older backup",
        "not the older one"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn two_live_player_restores_take_turns() {
    let dir = scratch("restore-turns");
    let targets = std::sync::Arc::new(layout(&dir.join("server"), "Map"));
    fs::create_dir_all(&targets.saves).unwrap();
    let backup = backup_of(&dir, &[("1.arkprofile", "backup"), ("2.arkprofile", "backup")]);
    for round in 0..50 {
        let now = format!("round {round}");
        for file in ["1.arkprofile", "2.arkprofile"] {
            fs::write(targets.saves.join(file), &now).unwrap();
        }
        let start = std::sync::Arc::new(std::sync::Barrier::new(2));
        let restores = ["1.arkprofile", "2.arkprofile"].map(|file| {
            let (targets, backup, start) = (targets.clone(), backup.clone(), start.clone());
            thread::spawn(move || {
                start.wait();
                restore(&backup, &targets, &Pick::One(file.into()))
            })
        });
        for restored in restores {
            assert_eq!(restored.join().unwrap().unwrap(), 1, "{now}");
        }
        assert_eq!(undo_restore(&targets).unwrap().len(), 1, "the later restore's undo is whole, {now}");
        let back = ["1.arkprofile", "2.arkprofile"]
            .iter()
            .filter(|file| fs::read_to_string(targets.saves.join(file)).unwrap() == now)
            .count();
        assert_eq!(back, 1, "it puts back only its own player, {now}");
    }
    let _ = fs::remove_dir_all(dir);
}

/// Copies a folder and everything in it, as copying a server does.
fn copy_tree(from: &Path, to: &Path) {
    let mut files = Vec::new();
    walk(from, None, &mut files, &mut Vec::new()).unwrap();
    for file in files {
        let copy = to.join(file.strip_prefix(from).unwrap());
        fs::create_dir_all(copy.parent().unwrap()).unwrap();
        fs::copy(&file, copy).unwrap();
    }
}

#[test]
fn undo_refuses_another_servers_restore_and_a_moved_cluster_folder() {
    let dir = scratch("undo-cluster");
    let backup = backup_of(&dir, &[("clusters/abc/123", "backup")]);
    let shared = dir.join("shared");
    fs::create_dir_all(shared.join("clusters").join("abc")).unwrap();
    fs::write(shared.join("clusters").join("abc").join("123"), "transfer").unwrap();
    let one = Targets {
        cluster: shared.clone(),
        ..layout(&dir.join("one"), "Map")
    };
    fs::create_dir_all(&one.saves).unwrap();
    assert_eq!(restore(&backup, &one, &Pick::Cluster).unwrap(), 1);
    // A copy shares the cluster folder, and takes the undo along with its files.
    copy_tree(&dir.join("one"), &dir.join("two"));
    let two = Targets {
        cluster: shared.clone(),
        owner: "copy".into(),
        ..layout(&dir.join("two"), "Map")
    };
    assert!(undo_restore(&two).is_err(), "the copy didn't make that restore");
    assert_eq!(
        fs::read_to_string(shared.join("clusters").join("abc").join("123")).unwrap(),
        "backup"
    );
    let elsewhere = Targets {
        cluster: dir.join("elsewhere"),
        ..layout(&dir.join("one"), "Map")
    };
    assert!(undo_restore(&elsewhere).is_err(), "the cluster folder changed since");
    assert!(!dir.join("elsewhere").exists());
    undo_restore(&one).unwrap();
    assert_eq!(
        fs::read_to_string(shared.join("clusters").join("abc").join("123")).unwrap(),
        "transfer",
        "its own server can"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cluster_data_only_restores_into_the_cluster_it_came_from() {
    let dir = scratch("data09");
    let backup = backup_of(&dir, &[("clusters/abc/123", "backup"), ("Map.ark", "world")]);
    let shared = dir.join("shared");
    // The server has since moved to cluster "new"; the old cluster's transfers may still be in use.
    let moved = Targets {
        cluster: shared.clone(),
        cluster_id: "new".into(),
        ..layout(&dir.join("one"), "Map")
    };
    fs::create_dir_all(&moved.saves).unwrap();
    assert!(restore(&backup, &moved, &Pick::Cluster).is_err());
    assert!(!shared.join("clusters").join("abc").exists() && !shared.join("clusters").join("new").exists());
    let none = Targets {
        cluster_id: String::new(),
        ..moved
    };
    assert!(
        restore(&backup, &none, &Pick::Cluster).is_err(),
        "a server in no cluster takes no cluster data"
    );
    assert_eq!(
        restore(&backup, &none, &Pick::World).unwrap(),
        1,
        "the rest of the backup still restores"
    );
    let same = Targets {
        cluster_id: "ABC".into(),
        ..none
    };
    assert_eq!(restore(&backup, &same, &Pick::Cluster).unwrap(), 1);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn restore_and_undo_refuse_a_junction_out_of_the_server() {
    let dir = scratch("restore-junction");
    let backup = backup_of(&dir, &[("Map.ark", "backup")]);
    let one = layout(&dir.join("one"), "Map");
    let other = dir.join("other");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("Map.ark"), "other world").unwrap();
    fs::create_dir_all(one.saves.parent().unwrap()).unwrap();
    // The map's folder now leads into another install.
    if !crate::paths::junction(&one.saves, &other) {
        eprintln!("skipped: couldn't make a junction");
        return;
    }
    assert!(restore(&backup, &one, &Pick::Everything).is_err());
    assert_eq!(fs::read_to_string(other.join("Map.ark")).unwrap(), "other world");
    assert!(!can_undo(&one), "refused before the undo was written");
    // A restore made into a real folder, which is redirected before its undo.
    fs::remove_dir(&one.saves).unwrap();
    fs::create_dir_all(&one.saves).unwrap();
    fs::write(one.saves.join("Map.ark"), "before").unwrap();
    assert_eq!(restore(&backup, &one, &Pick::Everything).unwrap(), 1);
    fs::remove_dir_all(&one.saves).unwrap();
    assert!(crate::paths::junction(&one.saves, &other));
    assert!(undo_restore(&one).is_err());
    assert_eq!(fs::read_to_string(other.join("Map.ark")).unwrap(), "other world");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn saves_redirected_outside_server_are_refused_whether_to_another_server_or_elsewhere() {
    let dir = scratch("restore-redirect");
    let backup = backup_of(&dir, &[("Map.ark", "backup")]);
    let (elsewhere, other_install) = (dir.join("saves-drive"), dir.join("other"));
    fs::create_dir_all(&elsewhere).unwrap();
    fs::create_dir_all(&other_install).unwrap();
    fs::write(other_install.join("Map.ark"), "other world").unwrap();
    let one = Targets {
        others: Some(vec![other_install.clone()]),
        ..layout(&dir.join("one"), "Map")
    };
    fs::create_dir_all(one.saves.parent().unwrap()).unwrap();
    // Any junction leading out of the profile's Saved folder (e.g. to host state) is refused.
    if !crate::paths::junction(&one.saves, &elsewhere) {
        eprintln!("skipped: couldn't make a junction");
        return;
    }
    let error = restore(&backup, &one, &Pick::Everything).unwrap_err().to_string();
    assert!(error.contains("leads outside"), "{error}");
    assert!(!elsewhere.join("Map.ark").exists());
    // Led into another server's install, it's refused, and says why.
    fs::remove_dir(&one.saves).unwrap();
    assert!(crate::paths::junction(&one.saves, &other_install));
    let error = restore(&backup, &one, &Pick::Everything).unwrap_err().to_string();
    assert!(error.contains("another server uses"), "{error}");
    assert_eq!(fs::read_to_string(other_install.join("Map.ark")).unwrap(), "other world");
    fs::remove_dir(&one.saves).unwrap();
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_shared_install_is_still_refused_outside_saved() {
    let dir = scratch("restore-shared-install");
    let backup = backup_of(&dir, &[("Map.ark", "backup")]);
    let install = dir.join("install");
    // Two profiles of one install: the other's folder holds this one's Saved folder.
    let one = Targets {
        others: Some(vec![install.clone()]),
        ..layout(&install, "Map")
    };
    let (binaries, elsewhere) = (install.join("ShooterGame").join("Binaries"), dir.join("saves-drive"));
    fs::create_dir_all(&binaries).unwrap();
    fs::create_dir_all(&elsewhere).unwrap();
    fs::create_dir_all(one.saves.parent().unwrap()).unwrap();
    if !crate::paths::junction(&one.saves, &binaries) {
        eprintln!("skipped: couldn't make a junction");
        return;
    }
    assert!(restore(&backup, &one, &Pick::Everything)
        .unwrap_err()
        .to_string()
        .contains("another server uses"));
    assert!(!binaries.join("Map.ark").exists());
    // Redirecting outside Saved to an unrelated folder is also refused.
    fs::remove_dir(&one.saves).unwrap();
    assert!(crate::paths::junction(&one.saves, &elsewhere));
    assert!(restore(&backup, &one, &Pick::Everything).is_err());
    assert!(!elsewhere.join("Map.ark").exists());
    fs::remove_dir(&one.saves).unwrap();
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_link_left_as_the_unfinished_undo_is_never_written_through() {
    let dir = scratch("undo-part-link");
    let backup = backup_of(&dir, &[("Map.ark", "backup")]);
    let one = layout(&dir.join("one"), "Map");
    fs::create_dir_all(&one.saves).unwrap();
    fs::write(one.saves.join("Map.ark"), "played").unwrap();
    let victim = dir.join("victim.txt");
    fs::write(&victim, "someone else's file").unwrap();
    // A hard link needs no special rights, and writing it writes the other file.
    fs::hard_link(&victim, one.undo_file().with_extension("part")).unwrap();
    assert_eq!(restore(&backup, &one, &Pick::Everything).unwrap(), 1);
    assert_eq!(fs::read_to_string(&victim).unwrap(), "someone else's file");
    assert!(can_undo(&one));
    let _ = fs::remove_dir_all(dir);
}

/// An undo as versions before this one wrote it: in the map's folder, with whole paths.
fn legacy_undo(saves: &Path, files: &[(PathBuf, &str)]) {
    let mut zip = ZipWriter::new(File::create(saves.join(UNDO_FILE)).unwrap());
    let mut manifest = Vec::new();
    for (index, (path, text)) in files.iter().enumerate() {
        zip.start_file(format!("files/{index}"), zip_options()).unwrap();
        zip.write_all(text.as_bytes()).unwrap();
        manifest.push(serde_json::json!({ "path": path, "existed": true, "index": index }));
    }
    zip.start_file("manifest.json", zip_options()).unwrap();
    zip.write_all(serde_json::to_string(&manifest).unwrap().as_bytes()).unwrap();
    zip.finish().unwrap();
}

#[test]
fn an_older_undo_is_used_only_inside_its_own_server() {
    let dir = scratch("undo-legacy");
    let (one, two) = (layout(&dir.join("one"), "Map"), layout(&dir.join("two"), "Map"));
    for targets in [&one, &two] {
        fs::create_dir_all(&targets.saves).unwrap();
        fs::write(targets.saves.join("Map.ark"), "restored").unwrap();
    }
    legacy_undo(&one.saves, &[(one.saves.join("Map.ark"), "before")]);
    assert!(can_undo(&one));
    undo_restore(&one).unwrap();
    assert_eq!(fs::read_to_string(one.saves.join("Map.ark")).unwrap(), "before");
    legacy_undo(&two.saves, &[(one.saves.join("Map.ark"), "copied along")]);
    assert!(undo_restore(&two).is_err(), "a path in another server");
    assert_eq!(fs::read_to_string(one.saves.join("Map.ark")).unwrap(), "before");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn an_older_undo_reaches_only_cluster_data_in_the_cluster_folder() {
    let dir = scratch("undo-legacy-cluster");
    // With no cluster folder set, it's the folder the installs are in, which holds the other's world too.
    let (one, two) = (
        Targets {
            cluster: dir.clone(),
            ..layout(&dir.join("one"), "Map")
        },
        layout(&dir.join("two"), "Map"),
    );
    for targets in [&one, &two] {
        fs::create_dir_all(&targets.saves).unwrap();
        fs::write(targets.saves.join("Map.ark"), "played").unwrap();
    }
    legacy_undo(&one.saves, &[(two.saves.join("Map.ark"), "older")]);
    assert!(undo_restore(&one).is_err());
    assert_eq!(
        fs::read_to_string(two.saves.join("Map.ark")).unwrap(),
        "played",
        "the other server's world is left alone"
    );
    fs::create_dir_all(dir.join("clusters").join("abc")).unwrap();
    fs::write(dir.join("clusters").join("abc").join("123"), "newer").unwrap();
    legacy_undo(&one.saves, &[(dir.join("clusters").join("abc").join("123"), "older")]);
    undo_restore(&one).unwrap();
    assert_eq!(
        fs::read_to_string(dir.join("clusters").join("abc").join("123")).unwrap(),
        "older",
        "cluster data still comes back"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn restores_of_different_servers_dont_wait_for_each_other() {
    let dir = scratch("restore-apart");
    // With no cluster folder set, every server's is the folder their installs are in.
    let (one, two) = (
        Targets {
            cluster: dir.clone(),
            ..layout(&dir.join("one"), "Map")
        },
        Targets {
            cluster: dir.clone(),
            ..layout(&dir.join("two"), "Map")
        },
    );
    let backup = backup_of(&dir, &[("Map.ark", "backup")]);
    let _held = restore_turn(&[one.saved(), &one.cluster]);
    let (sender, done) = std::sync::mpsc::channel();
    thread::spawn(move || sender.send(restore(&backup, &two, &Pick::World).map_err(|e| e.to_string())));
    assert_eq!(
        done.recv_timeout(StdDuration::from_secs(10))
            .expect("still waiting for the other server")
            .unwrap(),
        1
    );
}

#[test]
fn restores_into_each_others_folders_never_wait_for_each_other_for_good() {
    let dir = scratch("restore-crossed");
    let saved = |root: &str| dir.join(root).join("ShooterGame").join("Saved");
    // Each one's cluster folder is set to the other's Saved folder.
    let a = std::sync::Arc::new(Targets {
        cluster: saved("b"),
        ..layout(&dir.join("a"), "Map")
    });
    let b = std::sync::Arc::new(Targets {
        cluster: saved("a"),
        ..layout(&dir.join("b"), "Map")
    });
    let backup = backup_of(&dir, &[("clusters/abc/123", "backup")]);
    for round in 0..100 {
        let start = std::sync::Arc::new(std::sync::Barrier::new(2));
        let (sender, done) = std::sync::mpsc::channel();
        for targets in [a.clone(), b.clone()] {
            let (backup, start, sender) = (backup.clone(), start.clone(), sender.clone());
            thread::spawn(move || {
                start.wait();
                let _ = sender.send(restore(&backup, &targets, &Pick::Cluster).map_err(|e| e.to_string()));
            });
        }
        for _ in 0..2 {
            assert_eq!(
                done.recv_timeout(StdDuration::from_secs(60))
                    .unwrap_or_else(|_| panic!("stuck in round {round}"))
                    .unwrap(),
                1
            );
        }
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn two_servers_sharing_an_install_each_keep_their_own_undo() {
    let dir = scratch("shared-install");
    let install = dir.join("install");
    let a = Targets {
        owner: "a".into(),
        ..layout(&install, "Island")
    };
    let b = Targets {
        owner: "b".into(),
        ..layout(&install, "Center")
    };
    assert_ne!(
        a.staged_settings(),
        b.staged_settings(),
        "a setup restore of one can't be applied to the other"
    );
    for (targets, world) in [(&a, "Island.ark"), (&b, "Center.ark")] {
        fs::create_dir_all(&targets.saves).unwrap();
        fs::write(targets.saves.join(world), "played").unwrap();
        fs::create_dir_all(dir.join(world)).unwrap();
        assert_eq!(
            restore(&backup_of(&dir.join(world), &[(world, "backup")]), targets, &Pick::World).unwrap(),
            1
        );
    }
    for (targets, world) in [(&a, "Island.ark"), (&b, "Center.ark")] {
        assert!(can_undo(targets));
        undo_restore(targets).unwrap();
        assert_eq!(fs::read_to_string(targets.saves.join(world)).unwrap(), "played");
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_backup_never_replaces_one_already_holding_its_name() {
    let dir = scratch("taken-names");
    let (saves, out, players) = (dir.join("saves"), dir.join("out"), dir.join("players"));
    fs::create_dir_all(&saves).unwrap();
    fs::create_dir_all(&out).unwrap();
    fs::create_dir_all(&players).unwrap();
    fs::write(saves.join("Map.ark"), b"world").unwrap();
    fs::write(profile_file(&saves, "123"), b"profile").unwrap();
    // Another server's backups hold every name these could take in the next few seconds.
    let now = Local::now();
    let mut theirs = Vec::new();
    for second in -1..6 {
        let at = now + Duration::seconds(second);
        theirs.push(out.join(format!("Map_{}.zip", at.format(STAMP))));
        theirs.push(players.join(player_zip_name("connect", at, "Bob", "123")));
    }
    for path in &theirs {
        fs::write(path, b"theirs").unwrap();
    }
    let (world, _) = create(&saves, &out, false, &only_world("Map")).unwrap();
    let player = create_player(&saves, &players, "connect", "Bob", "123", usize::MAX)
        .unwrap()
        .unwrap();
    assert!(
        theirs.iter().all(|path| fs::read(path).unwrap() == b"theirs"),
        "nothing was replaced"
    );
    assert!(!theirs.contains(&world) && !theirs.contains(&player));
    assert!(stamp_of(&world).is_some(), "the new name still reads as a backup");
    assert_eq!(list_players(&players).len(), theirs.len() / 2 + 1);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_folder_with_only_settings_or_player_backups_still_has_backups_to_move() {
    let dir = scratch("old-backups");
    assert!(!has_backups(&dir));
    fs::create_dir_all(dir.join(SETTINGS_FOLDER)).unwrap();
    fs::write(dir.join(SETTINGS_FOLDER).join(settings_name(Local::now())), b"s").unwrap();
    assert!(has_backups(&dir), "a settings backup alone");
    fs::remove_dir_all(dir.join(SETTINGS_FOLDER)).unwrap();
    fs::create_dir_all(dir.join(PLAYER_FOLDER)).unwrap();
    fs::write(dir.join(PLAYER_FOLDER).join("connect-20260101000000-Bob-abc123.zip"), b"p").unwrap();
    assert!(has_backups(&dir), "a player backup alone");
    assert_eq!(move_all(&dir, &dir.join("new")).unwrap(), 1);
    assert!(!has_backups(&dir));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn an_incomplete_backup_still_reads_as_incomplete_when_listed_again() {
    let dir = scratch("incomplete");
    let saves = dir.join("saves");
    fs::create_dir_all(&saves).unwrap();
    fs::write(saves.join("Map.ark"), b"world").unwrap();
    fs::write(dir.join("not-a-folder"), b"x").unwrap();
    let mut what = only_world("Map");
    what.cluster = Some(("c1".into(), dir.join("not-a-folder")));
    let (made, failed) = create(&saves, &dir.join("out"), true, &what).unwrap();
    assert_eq!(failed.len(), 1);
    // Only the name on disk is left once the app is opened again.
    let listed = list(&dir.join("out"));
    assert_eq!(listed.len(), 1, "it still shows as a backup");
    assert_eq!(listed[0].0, made);
    let name = made.file_name().unwrap().to_string_lossy().into_owned();
    assert!(
        name.contains("Incomplete") && name.ends_with("_Manual.zip") && is_incomplete(&made, "Map"),
        "{name}"
    );
    what.cluster = None;
    assert!(!is_incomplete(&create(&saves, &dir.join("whole"), true, &what).unwrap().0, "Map"));
    // A whole backup of a map whose own name ends in the mark.
    fs::write(saves.join("Event_Incomplete.ark"), b"world").unwrap();
    let event = create(&saves, &dir.join("event"), false, &only_world("Event_Incomplete"))
        .unwrap()
        .0;
    assert!(!is_incomplete(&event, "Event_Incomplete"));
    assert!(newest_of_map(&dir.join("out"), "Map").is_none(), "it isn't the newest good backup");
    let _ = fs::remove_dir_all(dir);
}

#[cfg(windows)]
#[test]
fn backups_never_follow_junctions_and_a_world_backup_reads_only_the_top_folder() {
    let dir = scratch("junctions");
    let (saves, outside) = (dir.join("saves"), dir.join("outside"));
    fs::create_dir_all(&saves).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(saves.join("Map.ark"), b"world").unwrap();
    fs::write(outside.join("unrelated.txt"), b"x").unwrap();
    // A loop can never be read to its end, and the other leads out of the saves.
    assert!(crate::paths::junction(&saves.join("Loop"), &saves), "couldn't make a junction loop");
    assert!(
        crate::paths::junction(&saves.join("Linked"), &outside),
        "couldn't make a junction to the outside folder"
    );
    let (made, failed) = create(&saves, &dir.join("out"), false, &only_world("Map")).unwrap();
    assert!(failed.is_empty());
    assert_eq!(entries(&made).unwrap(), vec!["Map.ark".to_string()]);
    let advanced = Contents {
        before_update: None,
        advanced: true,
        profiles: true,
        ..only_world("Map")
    };
    let (made, failed) = create(&saves, &dir.join("out2"), false, &advanced).unwrap();
    assert!(failed.is_empty());
    assert_eq!(entries(&made).unwrap(), vec!["Map.ark".to_string()], "nothing through a junction");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn changing_the_backup_folder_takes_import_backups_along() {
    let dir = scratch("move-imports");
    let (from, to) = (dir.join("from"), dir.join("to"));
    fs::create_dir_all(from.join(IMPORT_FOLDER)).unwrap();
    fs::write(from.join(IMPORT_FOLDER).join("Import_01.01.2026_00.00.00.zip"), b"i").unwrap();
    assert!(has_backups(&from), "an import backup alone");
    assert_eq!(move_all(&from, &to).unwrap(), 1);
    assert!(to.join(IMPORT_FOLDER).join("Import_01.01.2026_00.00.00.zip").is_file());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn one_slow_backup_name_never_holds_up_another_backup() {
    let dir = scratch("slow-name");
    let (slow, quick) = (dir.join("slow.part"), dir.join("quick.part"));
    fs::write(&slow, b"a").unwrap();
    fs::write(&quick, b"b").unwrap();
    // A backup stuck on a slow drive, here held while it works out its name.
    let (release, stuck) = std::sync::mpsc::channel::<()>();
    let held = dir.clone();
    let stalled = thread::spawn(move || {
        rename_to_free(&slow, Local::now(), |_| {
            let _ = stuck.recv();
            held.join("slow.zip")
        })
    });
    thread::sleep(StdDuration::from_millis(100));
    let (done, finished) = std::sync::mpsc::channel();
    let other = dir.join("quick.zip");
    thread::spawn(move || done.send(rename_to_free(&quick, Local::now(), |_| other.clone()).is_ok()));
    let answer = finished.recv_timeout(StdDuration::from_secs(2));
    drop(release);
    stalled.join().unwrap().unwrap();
    assert_eq!(answer, Ok(true), "the other backup finished meanwhile");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn an_empty_placeholder_zip_is_never_a_backup_and_goes_once_old() {
    let dir = scratch("placeholder");
    let old = dir.join("Map_01.01.2026_10.00.00.zip");
    let placeholder = dir.join("Map_02.01.2026_10.00.00.zip");
    let made = dir.join("Map_03.01.2026_10.00.00.zip");
    fs::write(&old, b"old").unwrap();
    fs::write(&placeholder, b"").unwrap();
    fs::write(&made, b"new").unwrap();
    fs::write(dir.join("connect-20260101000000-Bob-123.zip"), b"").unwrap();
    assert_eq!(list(&dir).len(), 2, "not listed, so it can't be picked to restore");
    assert!(list_players(&dir).is_empty());
    assert_eq!(prune_simple(&dir, "Map", 2, &made).unwrap(), 0, "it never pushes a real backup out");
    assert!(old.exists());
    let now = std::time::SystemTime::now();
    assert_eq!(remove_stale_parts(&dir, "Map", now), 0, "it may still be being renamed into");
    assert_eq!(remove_stale_parts(&dir, "Map", now + StdDuration::from_secs(15 * 60)), 1);
    assert!(!placeholder.exists() && old.exists() && made.exists(), "only the empty one goes");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn import_backups_scrub_game_credentials_and_plugin_recovery_keeps_original_bytes() {
    let dir = crate::paths::TestDir::new("private-import");
    fs::create_dir_all(&*dir).unwrap();
    let backups = dir.join("backups");
    let ini = dir.join("GameUserSettings.INI");
    fs::write(&ini, "[ServerSettings]\rSpectatorPassword=local-secret\r\nDay=4\n").unwrap();
    let nested = "ShooterGame/Binaries/Win64/ArkApi/Plugins/shop/config.ini";
    let plugin_config = dir.join(nested);
    fs::create_dir_all(plugin_config.parent().unwrap()).unwrap();
    let raw = b"[Plugin]\r\nServerPassword=local-secret\r\n\xff";
    fs::write(&plugin_config, raw).unwrap();
    let made = create_import(&dir, &[ini, plugin_config], &backups, IMPORT_KEEP).unwrap();
    #[cfg(windows)]
    private_archive::verify(&File::open(&made).unwrap()).unwrap();
    let mut original = Vec::new();
    open_zip(&made)
        .unwrap()
        .by_name(nested)
        .unwrap()
        .read_to_end(&mut original)
        .unwrap();
    assert_eq!(original, raw);
    let mut text = String::new();
    open_zip(&made)
        .unwrap()
        .by_name("GameUserSettings.INI")
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    assert!(text.contains("Day=4"));
    assert!(!text.contains("local-secret"));

    let data = dir.join("database.db");
    fs::write(&data, b"\0\xffplugin").unwrap();
    let plugin_ini = dir.join("plugin.ini");
    fs::write(&plugin_ini, raw).unwrap();
    let plugins = create_plugins(&dir, &[data, plugin_ini], &backups).unwrap();
    #[cfg(windows)]
    private_archive::verify(&File::open(&plugins).unwrap()).unwrap();
    let mut recovered = Vec::new();
    open_zip(&plugins)
        .unwrap()
        .by_name("database.db")
        .unwrap()
        .read_to_end(&mut recovered)
        .unwrap();
    assert_eq!(recovered, b"\0\xffplugin");
    recovered.clear();
    open_zip(&plugins)
        .unwrap()
        .by_name("plugin.ini")
        .unwrap()
        .read_to_end(&mut recovered)
        .unwrap();
    assert_eq!(recovered, raw);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for file in [made, plugins] {
            assert_eq!(fs::metadata(file).unwrap().permissions().mode() & 0o077, 0);
        }
    }
}

#[test]
fn import_backups_reject_outside_and_linked_inputs_and_existing_output() {
    let dir = crate::paths::TestDir::new("unsafe-import");
    let server = dir.join("server");
    fs::create_dir_all(&server).unwrap();
    let backups = dir.join("backups");
    let other = dir.join("other");
    fs::write(&other, b"keep").unwrap();
    assert!(private_backup_file(&other).is_err());
    assert!(create_import(&server, std::slice::from_ref(&other), &backups, IMPORT_KEEP).is_err());
    assert!(create_plugins(&server, &[server.join("../other")], &backups).is_err());
    let linked = server.join("linked");
    fs::hard_link(&other, &linked).unwrap();
    assert!(create_plugins(&server, &[linked], &backups).is_err());
    assert_eq!(fs::read(&other).unwrap(), b"keep");
    assert_eq!(fs::read_dir(backups.join(IMPORT_FOLDER)).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn import_backups_refuse_a_redirected_output_directory() {
    let dir = crate::paths::TestDir::new("redirected-import");
    let backups = dir.join("backups");
    fs::create_dir_all(&backups).unwrap();
    std::os::unix::fs::symlink(&*dir, backups.join(IMPORT_FOLDER)).unwrap();
    let input = dir.join("save.ark");
    fs::write(&input, "world").unwrap();
    assert!(create_import(&dir, &[input], &backups, IMPORT_KEEP).is_err());
    assert!(list_imports(&dir).is_empty());
}

#[test]
fn only_the_newest_import_backups_are_kept() {
    let dir = scratch("import-keep");
    let imports = dir.join("backups").join(IMPORT_FOLDER);
    fs::create_dir_all(&imports).unwrap();
    let older: Vec<PathBuf> = (1..=4)
        .map(|day| imports.join(format!("Import_0{day}.01.2026_10.00.00.zip")))
        .collect();
    for path in &older {
        fs::write(path, b"old").unwrap();
    }
    fs::write(dir.join("save.ark"), b"world").unwrap();
    let made = create_import(&dir, &[dir.join("save.ark")], &dir.join("backups"), IMPORT_KEEP).unwrap();
    assert!(made.exists());
    assert_eq!(list_imports(&imports).len(), IMPORT_KEEP);
    assert!(
        older[2].exists() && older[3].exists() && !older[0].exists() && !older[1].exists(),
        "the oldest went"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_half_made_import_backup_left_behind_goes_once_old() {
    let dir = scratch("import-parts");
    let imports = dir.join("backups").join(IMPORT_FOLDER);
    fs::create_dir_all(&imports).unwrap();
    let (left, writing) = (
        imports.join("Import_01.01.2026_10.00.00.7.part"),
        imports.join("Import_01.01.2026_10.00.00.8.part"),
    );
    fs::write(&left, b"half").unwrap();
    fs::write(&writing, b"half").unwrap();
    let hour_ago = std::time::SystemTime::now() - StdDuration::from_secs(60 * 60);
    File::options().write(true).open(&left).unwrap().set_modified(hour_ago).unwrap();
    fs::write(dir.join("save.ark"), b"world").unwrap();
    create_import(&dir, &[dir.join("save.ark")], &dir.join("backups"), IMPORT_KEEP).unwrap();
    assert!(!left.exists(), "left by a copy that died");
    assert!(writing.exists(), "another copy may still be writing it");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn an_empty_incomplete_placeholder_is_cleared_once_old_but_a_real_one_stays() {
    let dir = scratch("incomplete-placeholder");
    let empty = dir.join("Map_Incomplete_02.01.2026_10.00.00.zip");
    let real = dir.join("Map_Incomplete_03.01.2026_10.00.00_Manual.zip");
    fs::write(&empty, b"").unwrap();
    fs::write(&real, b"some files").unwrap();
    let now = std::time::SystemTime::now();
    assert_eq!(remove_stale_parts(&dir, "Map", now), 0, "it may still be being renamed into");
    assert_eq!(remove_stale_parts(&dir, "Map", now + StdDuration::from_secs(15 * 60)), 1);
    assert!(!empty.exists() && real.exists());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn an_empty_zip_is_never_the_newest_backup() {
    let dir = scratch("newest-empty");
    fs::write(dir.join("Map_01.01.2026_10.00.00.zip"), b"world").unwrap();
    fs::write(dir.join("Map_02.01.2026_10.00.00.zip"), b"").unwrap();
    assert_eq!(
        newest_of_map(&dir, "Map").map(|at| at.format(STAMP).to_string()).as_deref(),
        Some("01.01.2026_10.00.00")
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn an_incomplete_backup_left_by_an_earlier_map_still_reads_as_incomplete() {
    let earlier = Path::new("Event_Incomplete_01.01.2026_10.00.00_Manual.zip");
    assert!(is_incomplete(earlier, "TheIsland_WP"), "made while the map was Event");
    assert!(!is_incomplete(earlier, "Event_Incomplete"), "a whole backup of the map now in use");
    assert!(!is_incomplete(Path::new("TheIsland_WP_01.01.2026_10.00.00.zip"), "Event"));
    assert!(
        !is_incomplete(Path::new("Notes_Incomplete_draft.zip"), "TheIsland_WP"),
        "only with a stamp after the mark"
    );
}

/// A zip of these files that says `owner` made it, or with no owner recorded when blank.
fn owned_zip(path: &Path, owner: &str, files: &[(&str, &str)]) {
    let comment = (!owner.is_empty()).then(|| format!("{}{owner}", String::from_utf8_lossy(BACKUP_OWNER)));
    zip_of(path, files.iter().copied(), comment, zip_options());
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn archived_sidecars_cannot_replace_or_replay_against_the_live_world() {
    let root = crate::paths::TestDir::new("restore-world-sidecars");
    let targets = layout(&root.join("server"), "Map");
    fs::create_dir_all(&targets.saves).unwrap();
    let world = targets.saves.join("Map.ark");
    let log = targets.saves.join("Map.ark-wal");
    fs::write(&world, b"live").unwrap();
    fs::write(&log, b"live pages").unwrap();
    fs::write(targets.undo_file(), b"prior undo").unwrap();
    fs::write(targets.queue_note(), b"pending").unwrap();
    for name in [
        "Map.ark-wal",
        "MAP.ARK-JOURNAL",
        "Map.ark-shm",
        "Map.ark-wal/subfile",
        "other/Map.ark-wal",
    ] {
        let zip = backup_of(&root, &[("Game.ini", "settings"), ("Map.ark", "older"), (name, "stale")]);
        let refuse = |pick| {
            let error = restore_owned_with(&zip, &targets, &pick, true, |_, _| panic!("must not touch queued edits")).unwrap_err();
            assert!(error.to_string().contains(name), "{error}");
            assert_eq!(fs::read(&world).unwrap(), b"live");
            assert_eq!(fs::read(&log).unwrap(), b"live pages");
            assert_eq!(fs::read(targets.undo_file()).unwrap(), b"prior undo");
            assert_eq!(fs::read(targets.queue_note()).unwrap(), b"pending");
        };
        refuse(Pick::Everything);
        if matches!(name, "Map.ark-wal" | "MAP.ARK-JOURNAL") {
            refuse(Pick::World);
            refuse(Pick::One("Map.ark".into()));
        }
    }
    let zip = backup_of(&root, &[("Map.ark-wal", "orphan"), ("Game.ini", "safe")]);
    assert!(restore(&zip, &targets, &Pick::Everything).is_err());
    fs::remove_file(targets.queue_note()).unwrap();
    assert_eq!(restore(&zip, &targets, &Pick::Settings).unwrap(), 1);
    assert_eq!(fs::read(&log).unwrap(), b"live pages");
}

#[test]
fn backup_skips_sqlite_scratch_files_and_preserves_uncheckpointed_worlds() {
    let root = crate::paths::TestDir::new("backup-world-sidecars");
    let saves = root.join("saves");
    let out = root.join("backups");
    fs::create_dir_all(saves.join("nested")).unwrap();
    fs::write(saves.join("Map.ark"), "world").unwrap();
    fs::write(saves.join("Map.ark-wal"), "").unwrap();
    fs::write(saves.join("Map.ark-shm"), "index").unwrap();
    let what = Contents {
        before_update: None,
        advanced: true,
        ..only_world("Map")
    };
    let (zip, failed) = create(&saves, &out, false, &what).unwrap();
    assert!(failed.is_empty(), "{failed:?}");
    let archive = open_zip(&zip).unwrap();
    assert!(archive.index_for_name("Map.ark-wal").is_none());
    assert!(archive.index_for_name("Map.ark-shm").is_none());
    assert!(create_made(&saves, &out, true, &what, true).is_err());
    assert_eq!(fs::read(saves.join("Map.ark-shm")).unwrap(), b"index");
    fs::write(saves.join("nested/Other.ARK"), "base").unwrap();
    let log = saves.join("nested/Other.ARK-wal");
    fs::write(&log, "newer pages").unwrap();
    let (zip, failed) = create(&saves, &out, false, &what).unwrap();
    assert!(failed.iter().any(|why| why.contains("Other.ARK-wal")), "{failed:?}");
    let archive = open_zip(&zip).unwrap();
    assert!(archive.index_for_name("nested/Other.ARK").is_none());
    assert!(archive.index_for_name("nested/Other.ARK-wal").is_none());
    assert_eq!(fs::read(&log).unwrap(), b"newer pages");
}

#[test]
fn a_world_restore_sets_a_journal_aside_and_undo_brings_the_pair_back() {
    let dir = scratch("bak04");
    let targets = layout(&dir, "Map");
    fs::create_dir_all(&targets.saves).unwrap();
    let file = |name: &str| targets.saves.join(name);
    for (name, text) in [
        ("Map.ark", "torn world"),
        ("Map.ark-journal", "hot"),
        ("Map.ark-wal", "log"),
        ("Other.ark-journal", "another world's"),
    ] {
        fs::write(file(name), text).unwrap();
    }
    let backup = backup_of(&dir, &[("Map.ark", "good world")]);
    assert_eq!(restore(&backup, &targets, &Pick::World).unwrap(), 1);
    assert_eq!(fs::read_to_string(file("Map.ark")).unwrap(), "good world");
    assert!(
        !file("Map.ark-journal").exists() && !file("Map.ark-wal").exists(),
        "a dead save's journal must not lie beside the restored world: {:?}",
        names_in(&targets.saves)
    );
    let aside: Vec<String> = names_in(&targets.saves).into_iter().filter(|n| n.ends_with(".aside")).collect();
    assert_eq!(
        aside.iter().map(|n| fs::read_to_string(file(n)).unwrap()).collect::<Vec<_>>(),
        ["hot", "log"],
        "renamed, never deleted: {aside:?}"
    );
    assert!(file("Other.ark-journal").exists(), "another world's journal is left alone");
    // One the restored world made since belongs to that world, not to the one coming back.
    fs::write(file("Map.ark-journal"), "newer").unwrap();
    undo_restore(&targets).unwrap();
    assert_eq!(fs::read_to_string(file("Map.ark")).unwrap(), "torn world");
    assert_eq!(fs::read_to_string(file("Map.ark-journal")).unwrap(), "hot");
    assert_eq!(fs::read_to_string(file("Map.ark-wal")).unwrap(), "log");
    assert!(
        names_in(&targets.saves)
            .iter()
            .any(|n| n.ends_with(".aside") && fs::read_to_string(file(n)).unwrap() == "newer"),
        "the newer one is kept too"
    );
    // What was set aside goes into no ordinary backup.
    let picked = pick_files(
        &targets.saves,
        &Contents {
            before_update: None,
            advanced: true,
            profiles: true,
            ..only_world("Map")
        },
        false,
        None,
        &mut Vec::new(),
    )
    .unwrap();
    assert!(!picked.iter().any(|p| p.extension().is_some_and(|x| x == "aside")), "{picked:?}");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_world_that_cannot_be_replaced_keeps_its_journal() {
    let dir = scratch("bak04-failed");
    let targets = layout(&dir, "Map");
    fs::create_dir_all(targets.saves.join("Map.ark")).unwrap();
    fs::write(targets.saves.join("Map.ark-journal"), "hot").unwrap();
    assert!(restore(&backup_of(&dir, &[("Map.ark", "good world")]), &targets, &Pick::World).is_err());
    assert_eq!(fs::read_to_string(targets.saves.join("Map.ark-journal")).unwrap(), "hot");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn incomplete_backups_stay_until_a_newer_whole_one_is_made() {
    let dir = scratch("fr1");
    let (saves, out) = (dir.join("saves"), dir.join("out"));
    fs::create_dir_all(&saves).unwrap();
    fs::write(saves.join("Map.ark"), b"world").unwrap();
    let mut what = only_world("Map");
    what.cluster = Some(("c1".into(), dir.join("unplugged").join("clusters").join("c1")));
    let made: Vec<Made> = (0..5)
        .map(|n| create_made_owned(&saves, &out, n == 1, &what, false, "me").unwrap())
        .collect();
    assert!(made.iter().all(|m| !m.failed.is_empty()));
    assert_eq!(
        made.iter().filter(|m| m.path.exists()).count(),
        5,
        "each holds a whole world, and no whole backup is newer"
    );
    // Not by the limits either, as nothing whole stands for them.
    assert_eq!(
        prune_incomplete(&out, "Map", &Limit::Newest(1), &made[4].path, "me", None).unwrap(),
        0
    );
    // Nor when the whole one is the older, as after the clock went back.
    let whole = out.join("Map_01.01.2026_00.00.00.zip");
    owned_zip(&whole, "me", &[("Map.ark", "w")]);
    assert_eq!(prune_incomplete(&out, "Map", &Limit::Newest(1), &whole, "me", None).unwrap(), 0);
    assert!(made.iter().all(|m| m.path.exists()));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_whole_backup_prunes_incomplete_ones_by_the_servers_own_limits_only() {
    let dir = scratch("fr1-limits");
    let at = |mark: &str, day: u32, end: &str| dir.join(format!("Map_{mark}{day:02}.01.2026_00.00.00{end}.zip"));
    let incomplete = |day: u32| at(INCOMPLETE, day, "");
    // Exercise both unmarked and owner-marked archives, whole and incomplete ones in turn.
    owned_zip(&incomplete(1), "", &[("Map.ark", "w"), (SETTINGS_FILE, r#"{"endpoint":"me"}"#)]);
    for day in [2, 4, 6, 7] {
        owned_zip(&incomplete(day), "me", &[("Map.ark", "w")]);
    }
    for day in [3, 5] {
        owned_zip(&at("", day, ""), "me", &[("Map.ark", "w")]);
    }
    let kept = [
        at(INCOMPLETE, 1, "_Manual"),
        dir.join("Other_Incomplete_01.01.2026_00.00.00.zip"),
        dir.join("Map_Incomplete_01.01.2025_00.00.00.zip"),
        dir.join("Map_Incomplete_02.01.2025_00.00.00.zip"),
        incomplete(9),
    ];
    for (path, owner) in kept.iter().zip(["me", "me", "another", "", "me"]) {
        owned_zip(path, owner, &[("Map.ark", "w")]);
    }
    let made = at("", 8, "");
    owned_zip(&made, "me", &[("Map.ark", "w")]);
    assert_eq!(
        prune_incomplete(&dir, "Map", &Limit::Newest(20), &made, "me", None).unwrap(),
        0,
        "the limits have room for all"
    );
    let tiers = |hours| {
        Limit::Tiers(
            Retention {
                keep_all_hours: hours,
                per_day_days: 0,
                per_day: 0,
                daily_days: 0,
            },
            60,
        )
    };
    assert_eq!(
        prune_incomplete(&dir, "Map", &tiers(24 * 36_500), &made, "me", None).unwrap(),
        0,
        "so have the tiers"
    );
    // Of days 9, 8, 7, 6, 5, 4, 3, 2 and 1 the newest five stay: the incomplete ones of 4, 2 and 1 go.
    assert_eq!(prune_incomplete(&dir, "Map", &Limit::Newest(5), &made, "me", None).unwrap(), 3);
    assert!([1, 2, 4].iter().all(|day| !incomplete(*day).exists()));
    assert!(incomplete(6).exists() && incomplete(7).exists());
    assert!(
        at("", 3, "").exists() && at("", 5, "").exists() && made.exists(),
        "whole ones are none of this"
    );
    // A whole one the person made is newer too.
    let manual = at("", 8, "_Manual");
    owned_zip(&manual, "me", &[("Map.ark", "w")]);
    assert_eq!(prune_incomplete(&dir, "Map", &tiers(0), &manual, "me", None).unwrap(), 2);
    assert!(!incomplete(6).exists() && !incomplete(7).exists());
    for path in &kept {
        assert!(
            path.exists(),
            "{}: foreign, unproven, manual, newer and other maps' stay",
            path.display()
        );
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn automatic_backups_from_before_the_owner_mark_are_pruned_and_unproven_ones_stay() {
    let dir = scratch("dif203");
    let old = |day: u32| dir.join(format!("Map_{day:02}.01.2026_00.00.00.zip"));
    let settings = |id: &str| format!("{{\"endpoint\":\"{id}\",\"name\":\"A\"}}");
    for day in 1..=3 {
        owned_zip(&old(day), "", &[("Map.ark", "w"), (SETTINGS_FILE, &settings("me"))]);
    }
    owned_zip(&old(4), "", &[("Map.ark", "w"), (SETTINGS_FILE, &settings("another"))]);
    owned_zip(&old(5), "", &[("Map.ark", "w")]);
    owned_zip(&old(6), "another", &[("Map.ark", "w"), (SETTINGS_FILE, &settings("me"))]);
    owned_zip(&old(7), "", &[("Map.ark", "w"), (SETTINGS_FILE, "not settings")]);
    let manual = dir.join("Map_01.01.2026_00.00.00_Manual.zip");
    owned_zip(&manual, "", &[("Map.ark", "w"), (SETTINGS_FILE, &settings("me"))]);
    let made = dir.join("Map_08.01.2026_00.00.00.zip");
    owned_zip(&made, "me", &[("Map.ark", "w")]);
    assert_eq!(
        prune_simple_owned(&dir, "Map", 2, &made, Some("me")).unwrap(),
        2,
        "its own from before the mark count and go"
    );
    assert!(!old(1).exists() && !old(2).exists() && old(3).exists() && made.exists());
    assert!(
        old(4).exists() && old(5).exists() && old(6).exists() && old(7).exists() && manual.exists(),
        "nothing unproven, foreign or manual goes"
    );
    let none = Retention {
        keep_all_hours: 0,
        per_day_days: 0,
        per_day: 0,
        daily_days: 0,
    };
    assert_eq!(prune_tiered_owned(&dir, "Map", &none, 60, &made, Some("me")).unwrap(), 1);
    assert!(!old(3).exists() && old(4).exists() && old(5).exists() && old(6).exists() && old(7).exists() && manual.exists());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_restore_that_stops_part_way_says_so_and_points_to_undo() {
    let dir = scratch("bak06");
    let targets = layout(&dir, "Map");
    fs::create_dir_all(targets.saves.join("a.arkprofile")).unwrap();
    fs::write(targets.saves.join("Map.ark"), "old").unwrap();
    let error = restore(
        &backup_of(&dir, &[("Map.ark", "new"), ("a.arkprofile", "p"), ("b.arkprofile", "p")]),
        &targets,
        &Pick::Everything,
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("1 of 3 files") && error.to_string().contains("Undo last restore"),
        "{error}"
    );
    assert_ne!(
        error.kind(),
        io::ErrorKind::PermissionDenied,
        "the web page reads that as another server's backup"
    );
    assert!(can_undo(&targets));
    undo_restore(&targets).unwrap();
    assert_eq!(fs::read_to_string(targets.saves.join("Map.ark")).unwrap(), "old");
    let _ = fs::remove_dir_all(dir);
}

#[cfg(windows)]
#[test]
fn one_archive_that_will_not_delete_does_not_stop_the_prune() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = scratch("bak10");
    let old = |day: u32| dir.join(format!("Map_{day:02}.01.2026_00.00.00.zip"));
    for day in 1..=4 {
        owned_zip(&old(day), "me", &[("Map.ark", "w")]);
    }
    let made = old(5);
    owned_zip(&made, "me", &[("Map.ark", "w")]);
    let held = File::options().read(true).share_mode(1).open(old(3)).unwrap();
    let error = prune_simple_owned(&dir, "Map", 2, &made, Some("me")).unwrap_err();
    assert!(!old(1).exists() && !old(2).exists(), "the others still go");
    assert!(old(3).exists() && error.to_string().contains("Map_03.01.2026"), "{error}");
    drop(held);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_stray_mod_list_or_ini_in_the_saves_does_not_break_a_backup() {
    let dir = scratch("bak11");
    let targets = layout(&dir, "Map");
    let (saves, ini) = (&targets.saves, &targets.ini);
    for d in [saves, ini] {
        fs::create_dir_all(d).unwrap();
    }
    let what = Contents {
        before_update: None,
        advanced: true,
        profiles: true,
        mods: vec![7],
        settings: vec![("Game.ini", ini.join("Game.ini"))],
        ..only_world("Map")
    };
    for everything in [false, true] {
        for (name, text) in [
            ("Map.ark", "world"),
            ("Map.mods", "stray"),
            ("Game.ini", "stray"),
            ("UserGameSettings.ini", "stray"),
        ] {
            fs::write(saves.join(name), text).unwrap();
        }
        fs::write(ini.join("Game.ini"), "real").unwrap();
        let made = create_made(saves, &dir.join("out"), true, &what, everything).unwrap();
        assert!(made.failed.is_empty(), "{:?}", made.failed);
        assert_eq!(mod_list(&made.path).unwrap(), Some(vec![7]));
        verify_archived(&made.path, saves, &made.archived).unwrap();
        assert_eq!(archived_sums(&made.path, saves, &made.archived).unwrap().len(), made.archived.len());
        assert!(made.archived.contains(&saves.join("Map.mods")) && made.archived.contains(&saves.join("Game.ini")));
        fs::write(saves.join("Game.ini"), "changed").unwrap();
        fs::write(ini.join("Game.ini"), "changed").unwrap();
        restore(&made.path, &targets, &Pick::Everything).unwrap();
        assert_eq!(fs::read_to_string(ini.join("Game.ini")).unwrap(), "real");
        assert_eq!(fs::read_to_string(saves.join("Game.ini")).unwrap(), "stray", "back where it was");
        assert!(!ini.join("GameUserSettings.ini").exists(), "a stray one never becomes the settings");
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_file_that_fails_part_way_leaves_no_entry() {
    let dir = scratch("bak12");
    fs::write(dir.join("a.txt"), "aaaa").unwrap();
    let path = dir.join("out.zip");
    let mut zip = ZipWriter::new(File::create(&path).unwrap());
    let mut temp = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(dir.join("temp"))
        .unwrap();
    add_file(&mut zip, &dir.join("a.txt"), "first", None, &mut temp).unwrap();
    // A copy that can be written but not read back fails just after its entry was started.
    let mut blind = File::create(dir.join("blind")).unwrap();
    assert!(add_file(&mut zip, &dir.join("a.txt"), "second", None, &mut blind).is_err());
    add_file(&mut zip, &dir.join("a.txt"), "third", None, &mut temp).unwrap();
    zip.finish().unwrap();
    let mut names = entries(&path).unwrap();
    names.sort();
    assert_eq!(names, ["first", "third"]);
    let mut zip = zip::ZipArchive::new(File::open(&path).unwrap()).unwrap();
    let mut text = String::new();
    io::Read::read_to_string(&mut zip.by_name("third").unwrap(), &mut text).unwrap();
    assert_eq!(text, "aaaa");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_move_whose_source_stayed_behind_can_be_retried() {
    let dir = scratch("bak15");
    let (from, to) = (dir.join("from"), dir.join("to"));
    for d in [&from, &to] {
        fs::create_dir_all(d).unwrap();
        fs::write(d.join("Map_01.01.2026_00.00.00.zip"), "same").unwrap();
    }
    assert_eq!(move_all(&from, &to).unwrap(), 1);
    assert!(!from.join("Map_01.01.2026_00.00.00.zip").exists() && to.join("Map_01.01.2026_00.00.00.zip").exists());
    // The same size isn't the same backup.
    fs::write(from.join("Map_01.01.2026_00.00.00.zip"), "diff").unwrap();
    assert!(move_all(&from, &to).is_err());
    assert_eq!(fs::read_to_string(from.join("Map_01.01.2026_00.00.00.zip")).unwrap(), "diff");
    // Nor is the same file, reached by another name for its folder, a second copy.
    assert!(move_all(&to, &to).is_err());
    assert!(to.join("Map_01.01.2026_00.00.00.zip").exists());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_half_made_move_is_cleaned_up_with_the_other_half_made_files() {
    let dir = scratch("bak15-part");
    for name in ["Map_01.01.2026_00.00.00.5.part", "Map_Incomplete_01.01.2026_00.00.00.5.part"] {
        fs::write(dir.join(name), "half").unwrap();
    }
    assert_eq!(remove_stale_parts(&dir, "Map", std::time::SystemTime::now() + STALE_PART * 2), 2);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn backups_stamped_in_the_future_never_push_out_real_ones() {
    let dir = scratch("bak16");
    let at = |when: DateTime<Local>| dir.join(format!("Map_{}.zip", when.format(STAMP)));
    let now = Local::now();
    let future: Vec<PathBuf> = (1..=3).map(|h| at(now + Duration::days(1) + Duration::hours(h))).collect();
    let real: Vec<PathBuf> = (1..=5).map(|h| at(now - Duration::hours(h))).collect();
    for path in future.iter().chain(&real) {
        owned_zip(path, "me", &[("Map.ark", "w")]);
    }
    assert_eq!(prune_simple_owned(&dir, "Map", 4, &real[0], Some("me")).unwrap(), 1);
    assert!(
        real[..4].iter().all(|p| p.exists()) && !real[4].exists(),
        "the newest four real ones stay"
    );
    assert!(future.iter().all(|p| p.exists()), "they wait until their time has passed");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_wipe_requires_unredacted_original_save_files() {
    let dir = crate::paths::TestDir::new("wipe-private-ini");
    let saves = dir.join("saves");
    fs::create_dir_all(&saves).unwrap();
    fs::write(saves.join("Map.ark"), "world").unwrap();
    let file = saves.join("mod.ini");
    fs::write(&file, "TokenDropRate=4\nModSecret=private\n").unwrap();
    let made = create_made(&saves, &dir.join("out"), true, &only_world("Map"), true).unwrap();
    assert!(made.archived.contains(&file));
    let error = verify_archived(&made.path, &saves, &made.archived).unwrap_err();
    assert!(error.to_string().contains("excluded from the backup"), "{error}");
    assert!(!error.to_string().contains("ModSecret"));
    assert_eq!(fs::read_to_string(&file).unwrap(), "TokenDropRate=4\nModSecret=private\n");
}

#[test]
fn a_wipe_is_refused_when_a_stored_file_does_not_read_back() {
    let dir = scratch("bak30");
    let saves = dir.join("saves");
    fs::create_dir_all(&saves).unwrap();
    fs::write(saves.join("Map.ark"), "world").unwrap();
    // Bytes that won't compress are stored as they are, so they can be found in the zip.
    let profile: Vec<u8> = crate::secure::random_bytes(64);
    fs::write(saves.join("a.arkprofile"), &profile).unwrap();
    let made = create_made(&saves, &dir.join("out"), true, &only_world("Map"), true).unwrap();
    verify_archived(&made.path, &saves, &made.archived).unwrap();
    let mut bytes = fs::read(&made.path).unwrap();
    let name_at = bytes.windows(12).position(|w| w == b"a.arkprofile").unwrap();
    // Past the name, the local header's extra field and the start of the compressed data.
    bytes[name_at + 12 + 40] ^= 0xff;
    fs::write(&made.path, bytes).unwrap();
    assert!(
        verify_archived(&made.path, &saves, &made.archived).is_err(),
        "the only copy of the profile can't be extracted"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_world_held_open_by_the_game_is_still_backed_up() {
    let dir = scratch("dif214");
    let source = dir.join("Map.ark");
    fs::write(&source, "a world").unwrap();
    let mut game = File::options().read(true).write(true).open(&source).unwrap();
    let mut temp = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(dir.join("copy"))
        .unwrap();
    copy_world(&source, &mut temp, io::copy).unwrap();
    // A change through a handle still open shows in SQLite's change counter, whatever the file's times say.
    let error = copy_world(&source, &mut temp, |file, temp| {
        let read = io::copy(file, temp)?;
        let modified = game.metadata()?.modified()?;
        game.rewind()?;
        game.write_all(b"A")?;
        game.set_modified(modified)?;
        Ok(read)
    })
    .unwrap_err();
    assert!(error.to_string().contains("changed during the copy"), "{error}");
    drop(game);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn the_page_counts_only_what_the_limits_will_delete() {
    let dir = scratch("bak05");
    let zip = |name: &str, owner: &str| owned_zip(&dir.join(name), owner, &[("Map.ark", "w")]);
    zip("Map_01.01.2026_00.00.00.zip", "me");
    zip("Map_02.01.2026_00.00.00.zip", "me");
    zip("Map_03.01.2026_00.00.00_Manual.zip", "");
    zip("Map_Incomplete_03.01.2026_00.00.00.zip", "me");
    assert_eq!(automatic_counts(&dir, "Map", "me"), (2, 0));
    zip("Map_04.01.2026_00.00.00.zip", "");
    zip("Map_05.01.2026_00.00.00.zip", "another");
    zip("Other_05.01.2026_00.00.00.zip", "me");
    fs::write(dir.join("Map_06.01.2026_00.00.00.zip"), "damaged").unwrap();
    assert_eq!(automatic_counts(&dir, "Map", "me"), (2, 4));
    assert_eq!(
        automatic_counts(&dir, "Map", "").0,
        0,
        "a server with no id can be shown to have made nothing"
    );
    let _ = fs::remove_dir_all(dir);
}

#[cfg(windows)]
#[test]
fn a_backup_lists_the_junctions_it_leaves_out() {
    let dir = scratch("bak13");
    let (saves, outside) = (dir.join("saves"), dir.join("outside"));
    fs::create_dir_all(&saves).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(saves.join("Map.ark"), b"world").unwrap();
    assert!(
        crate::paths::junction(&saves.join("Linked"), &outside),
        "couldn't make a junction to the outside folder"
    );
    let what = Contents {
        before_update: None,
        advanced: true,
        profiles: true,
        ..only_world("Map")
    };
    let made = create_made(&saves, &dir.join("out"), false, &what, false).unwrap();
    assert!(made.failed.is_empty(), "still a whole backup");
    assert_eq!(made.links, [saves.join("Linked")]);
    let _ = fs::remove_dir_all(dir);
}

#[cfg(windows)]
#[test]
fn a_journal_nobody_is_writing_is_called_left_over() {
    let dir = scratch("bak21");
    let journal = dir.join("Map.ark-journal");
    fs::write(&journal, "hot").unwrap();
    let left = stuck_save(&journal).to_string();
    assert!(left.contains("Map.ark-journal") && left.contains("Start the server once"), "{left}");
    let saving = File::options().write(true).open(&journal).unwrap();
    assert!(stuck_save(&journal).to_string().contains("save still in progress"));
    drop(saving);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_time_the_clocks_skipped_is_still_read() {
    /// Ten hours east, with 02:00 to 03:00 on 4 October 2026 skipped.
    #[derive(Clone, Copy, Debug)]
    struct Skips;
    impl TimeZone for Skips {
        type Offset = chrono::FixedOffset;
        fn from_offset(_: &chrono::FixedOffset) -> Self {
            Skips
        }
        fn offset_from_local_date(&self, _: &chrono::NaiveDate) -> chrono::LocalResult<chrono::FixedOffset> {
            unreachable!()
        }
        fn offset_from_local_datetime(&self, at: &NaiveDateTime) -> chrono::LocalResult<chrono::FixedOffset> {
            let gap = at.date() == chrono::NaiveDate::from_ymd_opt(2026, 10, 4).unwrap() && at.hour() == 2;
            if gap {
                chrono::LocalResult::None
            } else {
                chrono::LocalResult::Single(chrono::FixedOffset::east_opt(36_000).unwrap())
            }
        }
        fn offset_from_utc_date(&self, _: &chrono::NaiveDate) -> chrono::FixedOffset {
            unreachable!()
        }
        fn offset_from_utc_datetime(&self, _: &NaiveDateTime) -> chrono::FixedOffset {
            chrono::FixedOffset::east_opt(36_000).unwrap()
        }
    }
    let at = |text: &str| local_time(&Skips, parse_stamp(text).unwrap()).unwrap().naive_local();
    assert_eq!(at("04.10.2026_02.30.00"), parse_stamp("04.10.2026_03.30.00").unwrap());
    assert_eq!(at("04.10.2026_01.30.00"), parse_stamp("04.10.2026_01.30.00").unwrap());
}

#[test]
fn a_write_ahead_log_holding_anything_refuses_the_copy() {
    let dir = scratch("dif214-wal");
    let (source, log) = (dir.join("Map.ark"), dir.join("Map.ark-wal"));
    fs::write(&source, "a world").unwrap();
    fs::write(&log, "").unwrap();
    let mut temp = File::create(dir.join("copy")).unwrap();
    copy_world(&source, &mut temp, io::copy).expect("an empty log holds no part of the world");
    let error = copy_world(&source, &mut temp, |file, temp| {
        let read = io::copy(file, temp)?;
        fs::write(&log, "pages")?;
        Ok(read)
    })
    .expect_err("a log filled during the copy can be checkpointed into the world without its counter moving");
    assert!(error.to_string().contains("Map.ark-wal"), "{error}");
    assert!(copy_world(&source, &mut temp, io::copy).is_err(), "nor is a copy begun beside one");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn the_page_reads_each_archive_once_until_it_changes() {
    let dir = scratch("bak05-cache");
    let zip = |name: &str, owner: &str| owned_zip(&dir.join(name), owner, &[("Map.ark", "w")]);
    zip("Map_01.01.2026_00.00.00.zip", "me");
    zip("Map_02.01.2026_00.00.00.zip", "another");
    zip("Map_Incomplete_03.01.2026_00.00.00.zip", "me");
    let opened = || ARCHIVES_READ.with(|n| n.replace(0));
    opened();
    assert_eq!(automatic_counts(&dir, "Map", "me"), (1, 1));
    assert_eq!(opened(), 3, "each archive is opened once");
    assert_eq!(automatic_counts(&dir, "Map", "me"), (1, 1));
    assert_eq!(opened(), 0, "an unchanged archive isn't opened again");
    // Another size, as a file put in its place would have.
    owned_zip(&dir.join("Map_02.01.2026_00.00.00.zip"), "me", &[("Map.ark", "w"), ("more", "w")]);
    assert_eq!(automatic_counts(&dir, "Map", "me"), (2, 0));
    assert_eq!(opened(), 1, "only the one that changed is");
    fs::remove_file(dir.join("Map_01.01.2026_00.00.00.zip")).unwrap();
    assert_eq!(automatic_counts(&dir, "Map", "me"), (1, 0));
    // A deletion never goes by what was remembered.
    zip("made.zip", "me");
    opened();
    prune_simple_owned(&dir, "Map", 1, &dir.join("made.zip"), Some("me")).unwrap();
    assert!(opened() > 0);
    let _ = fs::remove_dir_all(dir);
}

#[cfg(windows)]
#[test]
fn an_incomplete_backup_that_will_not_delete_is_reported() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = scratch("bak01-stuck");
    let old = |day: u32| dir.join(format!("Map_Incomplete_{day:02}.01.2026_00.00.00.zip"));
    for day in 1..=3 {
        owned_zip(&old(day), "me", &[("Map.ark", "w")]);
    }
    let made = dir.join("Map_04.01.2026_00.00.00.zip");
    owned_zip(&made, "me", &[("Map.ark", "w")]);
    let held = File::options().read(true).share_mode(1).open(old(1)).unwrap();
    let error = prune_incomplete(&dir, "Map", &Limit::Newest(1), &made, "me", None).unwrap_err();
    assert!(error.to_string().contains("Map_Incomplete_01.01.2026"), "{error}");
    assert!(!old(2).exists() && !old(3).exists(), "the others still go");
    drop(held);
    assert_eq!(prune_incomplete(&dir, "Map", &Limit::Newest(1), &made, "me", None).unwrap(), 1);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn extract_skips_symlink_and_trailing_dot_entries() {
    let dir = scratch("extract-hardening");
    let archive = dir.join("mixed.zip");
    let mut zip = ZipWriter::new(File::create(&archive).unwrap());
    zip.add_symlink("link.txt", "/etc/passwd", SimpleFileOptions::default()).unwrap();
    zip.start_file("bad./inside.txt", SimpleFileOptions::default()).unwrap();
    zip.write_all(b"trailing dot").unwrap();
    zip.start_file("ok.txt", SimpleFileOptions::default()).unwrap();
    zip.write_all(b"good").unwrap();
    zip.finish().unwrap();
    let target = dir.join("out");
    extract(&archive, &target, |_| false).unwrap();
    assert_eq!(fs::read(target.join("ok.txt")).unwrap(), b"good");
    assert!(!target.join("link.txt").exists());
    assert!(!target.join("bad.").exists());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn restore_treats_reserved_prefixes_and_settings_case_insensitively() {
    assert!(!would_restore("serversettings.json", &Pick::Everything));
    assert!(!would_restore("CLUSTERS/other/data", &Pick::Everything));
    assert!(!would_restore("savegames/mod.sav", &Pick::Everything));
    assert!(!would_restore("Map.MODS", &Pick::Everything));
    assert!(would_restore("CLUSTERS/abc/data", &Pick::Cluster));
    assert!(would_restore("savegames/mod.sav", &Pick::ModData));
    assert!(would_restore("game.ini", &Pick::Settings));
    assert!(would_restore("gameusersettings.ini", &Pick::Settings));
    assert!(cluster_matches("CLUSTERS/other/data", "mine").is_err());
    assert!(cluster_matches("CLUSTERS/mine/data", "mine").is_ok());
}

#[test]
fn old_server_logs_skips_live_logs_in_any_case() {
    let dir = scratch("live-log-case");
    fs::write(dir.join("shootergame.log"), "live").unwrap();
    fs::write(dir.join("SHOOTERGAME_2.LOG"), "live2").unwrap();
    fs::write(dir.join("ShooterGame-backup.log"), "old").unwrap();
    let old = old_server_logs(&dir);
    assert_eq!(old, vec![dir.join("ShooterGame-backup.log")]);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn add_folders_refuses_unsafe_cluster_id() {
    let dir = scratch("unsafe-cluster-id");
    let (saves, backups, secret) = (dir.join("saves"), dir.join("backups"), dir.join("secret"));
    fs::create_dir_all(&saves).unwrap();
    fs::create_dir_all(&secret).unwrap();
    fs::write(saves.join("Map.ark"), "world").unwrap();
    fs::write(secret.join("operators.json"), "top-secret").unwrap();
    let what = Contents {
        before_update: None,
        map: "Map".into(),
        advanced: false,
        profiles: false,
        cluster: Some(("../secret".into(), secret.clone())),
        settings: Vec::new(),
        mods: Vec::new(),
        save_games: None,
        server: None,
    };
    let made = create_made(&saves, &backups, false, &what, false).unwrap();
    assert!(
        made.failed.iter().any(|item| item.contains("unsafe cluster ID")),
        "{:?}",
        made.failed
    );
    let listed = entries(&made.path).unwrap();
    assert!(!listed.iter().any(|entry| entry.contains("operators.json")), "{listed:?}");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn undo_restore_recreates_missing_subdirectory_and_sized_skips_zip_directories() {
    let dir = scratch("undo-mkdir-and-sized");
    let backup = backup_of(&dir, &[("Map.ark", "backup"), ("SaveGames/sub/mod.sav", "restored")]);
    let one = layout(&dir.join("one"), "Map");
    fs::create_dir_all(&one.saves).unwrap();
    fs::create_dir_all(one.save_games.join("sub")).unwrap();
    fs::write(one.saves.join("Map.ark"), "before").unwrap();
    fs::write(one.save_games.join("sub").join("mod.sav"), "before-mod").unwrap();
    restore(&backup, &one, &Pick::ModData).unwrap();
    assert_eq!(fs::read_to_string(one.save_games.join("sub").join("mod.sav")).unwrap(), "restored");
    fs::remove_dir_all(one.save_games.join("sub")).unwrap();
    undo_restore(&one).unwrap();
    assert_eq!(
        fs::read_to_string(one.save_games.join("sub").join("mod.sav")).unwrap(),
        "before-mod"
    );

    // A directory named like a backup zip must not be listed by `list` or `newest_of_map`.
    let fake_dir = dir.join("fake-backups");
    fs::create_dir_all(fake_dir.join("Map_01.01.2026_00.00.00.zip")).unwrap();
    assert!(list(&fake_dir).is_empty());
    assert!(newest_of_map(&fake_dir, "Map").is_none());

    // `private_backup_scratch` must retry past an occupied `.0.part`.
    let target = fake_dir.join("Import_01.01.2026_00.00.00.zip");
    fs::write(target.with_extension("0.part"), "occupied").unwrap();
    let (partial, file) = private_backup_scratch(&target, [0, 1]).unwrap();
    drop(file);
    assert_eq!(partial, target.with_extension("1.part"));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn write_undo_refuses_leaf_symlink_inside_saved() {
    #[cfg(unix)]
    {
        let dir = scratch("undo-leaf-symlink");
        let backup = backup_of(&dir, &[("Map.ark", "backup")]);
        let one = layout(&dir.join("one"), "Map");
        let secret = dir.join("hub-secret.json");
        fs::write(&secret, "secret-token").unwrap();
        fs::create_dir_all(&one.saves).unwrap();
        std::os::unix::fs::symlink(&secret, one.saves.join("Map.ark")).unwrap();
        assert!(restore(&backup, &one, &Pick::Everything).is_err());
        assert!(!can_undo(&one));
        assert_eq!(fs::read_to_string(&secret).unwrap(), "secret-token");
        let _ = fs::remove_dir_all(dir);
    }
}
