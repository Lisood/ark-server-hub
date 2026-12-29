use super::*;

#[test]
fn extract_stays_in_the_folder_and_leaves_no_part_files() {
    let dir = scratch("extract");
    let target = dir.join("out");
    zip_of(
        &dir.join("a.zip"),
        [
            ("keep/me.txt", "ok"),
            ("../escape.txt", "no"),
            ("tool.exe", "x"),
            ("C:drive.txt", "no"),
            ("me.txt:stream", "no"),
        ],
        None,
        zip_options(),
    );
    extract(&dir.join("a.zip"), &target, |name| name == "tool.exe").unwrap();
    assert_eq!(fs::read_to_string(target.join("keep").join("me.txt")).unwrap(), "ok");
    assert!(!dir.join("escape.txt").exists() && !target.join("tool.exe").exists());
    assert!(!target.join("keep").join("me.txt.part").exists());
    assert!(!target.join("C:drive.txt").exists() && !target.join("me.txt:stream").exists());
    assert_eq!(fs::read_dir(&target).unwrap().count(), 1);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn locked_settings_and_mod_saves_all_reach_the_backup() {
    let dir = scratch("locked-ini");
    let (saves, ini, mods) = (dir.join("Saved"), dir.join("ini"), dir.join("SaveGames"));
    for d in [&saves, &ini, &mods] {
        fs::create_dir_all(d).unwrap();
    }
    fs::write(saves.join("Map.ark"), "world").unwrap();
    fs::write(ini.join("Game.ini"), "[game]").unwrap();
    fs::write(ini.join("GameUserSettings.ini"), "[user]").unwrap();
    fs::write(mods.join("Mod.sav"), "mod").unwrap();
    crate::ini::set_locked(&ini, true);
    let settings = vec![
        ("Game.ini", ini.join("Game.ini")),
        ("GameUserSettings.ini", ini.join("GameUserSettings.ini")),
    ];
    let what = Contents {
        before_update: None,
        map: "Map".into(),
        advanced: false,
        profiles: false,
        cluster: None,
        settings,
        mods: Vec::new(),
        save_games: Some(mods),
        server: None,
    };
    let made = create(&saves, &dir.join("Backups"), true, &what);
    crate::ini::set_locked(&ini, false);
    let (backup, failed) = made.unwrap();
    assert!(failed.is_empty(), "{failed:?}");
    let mut names = entries(&backup).unwrap();
    names.sort();
    assert_eq!(names, ["Game.ini", "GameUserSettings.ini", "Map.ark", "SaveGames/Mod.sav"]);
    assert!(
        fs::read_dir(dir.join("Backups"))
            .unwrap()
            .flatten()
            .all(|e| e.file_name().to_string_lossy().ends_with(".zip")),
        "no temp left"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn both_names_of_the_user_settings_restore_to_the_real_one() {
    let dir = scratch("ini-names");
    let targets = Targets {
        map: "Map".into(),
        save_games: dir.join("g"),
        saves: dir.join("s"),
        ini: dir.join("ini"),
        cluster: dir.join("c"),
        cluster_id: "abc".into(),
        owner: String::new(),
        others: None,
    };
    for (n, inside) in ["GameUserSettings.ini", "UserGameSettings.ini"].into_iter().enumerate() {
        let zip = dir.join(format!("{n}.zip"));
        zip_of(&zip, [(inside, "user"), ("Game.ini", "game")], None, zip_options());
        assert_eq!(restore(&zip, &targets, &Pick::Settings).unwrap(), 2, "{inside}");
        assert_eq!(fs::read_to_string(dir.join("ini").join("GameUserSettings.ini")).unwrap(), "user");
        fs::remove_file(dir.join("ini").join("GameUserSettings.ini")).unwrap();
    }
    assert!(!dir.join("ini").join("UserGameSettings.ini").exists());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_failed_backup_leaves_nothing_behind() {
    let dir = scratch("failed-backup");
    let saves = dir.join("Saved");
    fs::create_dir_all(&saves).unwrap();
    fs::write(saves.join("Map.ark"), "world").unwrap();
    let what = Contents {
        before_update: None,
        map: "Map".into(),
        advanced: false,
        profiles: false,
        cluster: None,
        settings: Vec::new(),
        mods: Vec::new(),
        save_games: None,
        server: None,
    };
    // A folder where the finished zip must go makes the last step fail.
    let blocked = dir.join("Backups");
    fs::create_dir_all(&blocked).unwrap();
    let stamp = Local::now().format(STAMP).to_string();
    let clash = blocked.join(format!("Map_{stamp}.zip"));
    fs::create_dir_all(&clash).unwrap();
    if create(&saves, &blocked, false, &what).is_err() {
        assert!(fs::read_dir(&blocked)
            .unwrap()
            .flatten()
            .all(|e| !e.file_name().to_string_lossy().ends_with(".part")));
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn player_zip_names_round_trip_and_clean_the_name() {
    let at = Local.with_ymd_and_hms(2026, 11, 8, 12, 30, 5).unwrap();
    let name = player_zip_name("connect", at, "Rex: the \"big\" one-eyed", "0002abc");
    assert_eq!(name, "connect-20261108123005-Rex_ the _big_ one_eyed-0002abc.zip");
    let parsed = parse_player_zip(Path::new(&name)).unwrap();
    assert_eq!(
        (parsed.status.as_str(), parsed.id.as_str(), parsed.at),
        ("connect", "0002abc", Some(at))
    );
    assert_eq!(clean_file_name("  "), "Player");
    assert!(parse_player_zip(Path::new("world-backup.zip")).is_none() && parse_player_zip(Path::new("a-b-c-../x.zip")).is_none());
}

#[test]
fn only_the_profile_file_is_picked_from_a_player_zip() {
    let names: Vec<String> = [
        "0002abc.arkprofile",
        "0002abc.profilebak",
        "1.arktribe",
        "deep/0003.arkprofile",
        "..\\x.arkprofile",
        ".arkprofile",
    ]
    .map(String::from)
    .to_vec();
    assert_eq!(names.iter().filter_map(|n| player_entry_id(n)).collect::<Vec<_>>(), ["0002abc"]);
    assert!(player_id_ok("0002a1b2") && !player_id_ok("../x") && !player_id_ok(""));
}

#[test]
fn each_player_keeps_their_newest_zips_and_others_are_left_alone() {
    let dir = scratch("player-prune");
    for (stamp, id) in [
        ("20260101000000", "aaa"),
        ("20260102000000", "aaa"),
        ("20260103000000", "aaa"),
        ("20260101000000", "bbb"),
    ] {
        zip_of(
            &dir.join(format!("connect-{stamp}-Rex-{id}.zip")),
            [("x.arkprofile", "p")],
            None,
            zip_options(),
        );
    }
    assert_eq!(prune_player(&dir, "aaa", 2), 1);
    assert!(!dir.join("connect-20260101000000-Rex-aaa.zip").exists());
    assert!(dir.join("connect-20260102000000-Rex-aaa.zip").exists() && dir.join("connect-20260101000000-Rex-bbb.zip").exists());
    assert_eq!(prune_player(&dir, "aaa", 0), 1, "a limit of zero still keeps the newest");
    assert_eq!(list_players(&dir).len(), 2);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_player_backup_is_made_and_restored_with_the_current_file_saved_first() {
    let dir = scratch("player-restore");
    let (saves, backups) = (dir.join("saves"), dir.join("backups"));
    fs::create_dir_all(&saves).unwrap();
    let profile = saves.join("0002abc.arkprofile");
    fs::write(&profile, "old level").unwrap();
    let old_time = UNIX_EPOCH + StdDuration::from_secs(1_684_682_103);
    let new_time = old_time + StdDuration::from_secs(121);
    fs::OpenOptions::new()
        .write(true)
        .open(&profile)
        .unwrap()
        .set_modified(old_time)
        .unwrap();
    fs::write(saves.join("0002abc.profilebak"), "spare").unwrap();
    assert!(
        create_player(&saves, &backups, "connect", "Rex", "9999", 5).unwrap().is_none(),
        "no profile, no zip"
    );
    let made = create_player(&saves, &backups, "connect", "Rex", "0002abc", 5).unwrap().unwrap();
    assert_eq!(entries(&made).unwrap(), ["0002abc.arkprofile"]);
    fs::write(&profile, "new level").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&profile)
        .unwrap()
        .set_modified(new_time)
        .unwrap();
    assert_eq!(restore_player(&made, &saves, &backups).unwrap(), 1);
    assert_eq!(profile.metadata().unwrap().modified().unwrap(), old_time);
    assert_eq!(fs::read_to_string(saves.join("0002abc.arkprofile")).unwrap(), "old level");
    assert_eq!(fs::read_to_string(saves.join("0002abc.profilebak")).unwrap(), "spare");
    let safety = list_players(&backups)
        .into_iter()
        .find(|b| b.status == "restore")
        .expect("the replaced file is saved first");
    let mut copy = zip::ZipArchive::new(File::open(&safety.path).unwrap()).unwrap();
    let mut text = String::new();
    let mut entry = copy.by_name("0002abc.arkprofile").unwrap();
    io::Read::read_to_string(&mut entry, &mut text).unwrap();
    assert_eq!(text, "new level");
    assert_eq!(entry_modified(&entry), Some(new_time));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn settings_come_back_from_a_backup_after_the_current_ones_are_saved() {
    let dir = scratch("settings-restore");
    let (ini, backups) = (dir.join("ini"), dir.join("ConfigBackups"));
    fs::create_dir_all(&ini).unwrap();
    let game = ini.join("Game.ini");
    fs::write(&game, "[A]\nOld=1\n").unwrap();
    let old_time = UNIX_EPOCH + StdDuration::from_secs(1_684_682_103);
    let new_time = old_time + StdDuration::from_secs(121);
    fs::OpenOptions::new()
        .write(true)
        .open(&game)
        .unwrap()
        .set_modified(old_time)
        .unwrap();
    fs::write(ini.join("GameUserSettings.ini"), "[B]\nOld=1\n").unwrap();
    let files = [
        ("GameUserSettings.ini", ini.join("GameUserSettings.ini")),
        ("Game.ini", ini.join("Game.ini")),
    ];
    let made = create_settings(&files, &backups, 10).unwrap().unwrap();
    fs::write(&game, "[A]\nNew=2\n").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&game)
        .unwrap()
        .set_modified(new_time)
        .unwrap();
    // The restore's own safety copy must not share the name of the backup it restores from.
    thread::sleep(StdDuration::from_millis(1100));
    assert_eq!(restore_settings(&made, &ini, &backups, 10).unwrap(), 2);
    assert_eq!(fs::read_to_string(ini.join("Game.ini")).unwrap(), "[A]\nOld=1\n");
    assert_eq!(game.metadata().unwrap().modified().unwrap(), old_time);
    let copies = list_settings(&backups);
    assert_eq!(copies.len(), 2, "the files as they were before are kept too");
    let mut safety = open_zip(&copies.iter().find(|(path, _)| path != &made).unwrap().0).unwrap();
    assert_eq!(entry_modified(&safety.by_name("Game.ini").unwrap()), Some(new_time));
    delete_backup_file(&backups, &made).unwrap();
    assert!(delete_backup_file(&backups, &ini.join("Game.ini")).is_err());
    assert_eq!(list_settings(&backups).len(), 1);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn deleting_a_world_backup_takes_only_a_backup_in_the_folder() {
    let dir = scratch("delete-world");
    let stamp = Local::now().format(STAMP).to_string();
    let manual = dir.join(format!("TheIsland_WP_{stamp}{MANUAL_SUFFIX}"));
    let deeper = dir.join("Old");
    fs::create_dir_all(&deeper).unwrap();
    let nested = deeper.join(format!("TheIsland_WP_{stamp}.zip"));
    let stranger = dir.join("notes.zip");
    for file in [&manual, &nested, &stranger] {
        fs::write(file, "zip").unwrap();
    }
    delete_backup_file(&dir, &manual).unwrap();
    assert!(!manual.exists());
    assert!(delete_backup_file(&dir, &nested).is_err() && nested.exists());
    assert!(delete_backup_file(&dir, &stranger).is_err() && stranger.exists());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn settings_restore_saves_the_one_file_that_exists_and_player_restore_skips_odd_names() {
    let dir = scratch("settings-one-file");
    let (ini, backups) = (dir.join("ini"), dir.join("ConfigBackups"));
    fs::create_dir_all(&ini).unwrap();
    fs::create_dir_all(&backups).unwrap();
    let made = backups.join("ConfigBackup_2026-01-01_00-00-00.zip");
    zip_of(
        &made,
        [(
            "Game.ini", "[Old]
",
        )],
        None,
        zip_options(),
    );
    fs::write(
        ini.join("Game.ini"),
        "[Mine]
Keep=1
",
    )
    .unwrap();
    assert_eq!(restore_settings(&made, &ini, &backups, 10).unwrap(), 1);
    let safety = list_settings(&backups)
        .into_iter()
        .find(|(p, _)| *p != made)
        .expect("the current file is saved though GameUserSettings.ini is missing")
        .0;
    assert_eq!(entries(&safety).unwrap(), ["Game.ini"]);
    let odd = backups.join("connect-20260101000000-Rex-aaa.zip");
    zip_of(&odd, [("a b.arkprofile", "x")], None, zip_options());
    assert!(restore_player(&odd, &dir.join("saves"), &backups).is_err());
    assert!(!dir.join("saves").join("a b.arkprofile").exists());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn player_restore_rejects_wrong_empty_or_multiple_profiles_before_writing() {
    let dir = scratch("player-identity");
    let saves = dir.join("saves");
    fs::create_dir_all(&saves).unwrap();
    let archive = dir.join("connect-20260101000000-Rex-aaa.zip");
    fs::write(saves.join("aaa.arkprofile"), "current").unwrap();
    for entries in [
        vec![("bbb.arkprofile", "wrong")],
        vec![("aaa.arkprofile", "")],
        vec![("aaa.arkprofile", "old"), ("bbb.arkprofile", "wrong")],
        vec![("aaa.arkprofile.arkprofile", "old")],
    ] {
        zip_of(&archive, entries, None, zip_options());
        assert!(restore_player(&archive, &saves, &dir.join("safety")).is_err());
        assert_eq!(fs::read_to_string(saves.join("aaa.arkprofile")).unwrap(), "current");
        assert!(!saves.join("bbb.arkprofile").exists());
        assert!(!dir.join("safety").exists());
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn old_logs_go_by_count_and_by_age_and_the_live_log_stays() {
    let dir = scratch("log-prune");
    for n in 0..5 {
        fs::write(dir.join(format!("hub_{n}.log")), "x").unwrap();
        thread::sleep(StdDuration::from_millis(30));
    }
    fs::write(dir.join("hub.log"), "live").unwrap();
    let now = std::time::SystemTime::now();
    assert_eq!(prune_logs(&dir, "hub_", 3, LOG_DAYS, now), 2);
    assert!(dir.join("hub.log").exists() && dir.join("hub_4.log").exists() && !dir.join("hub_0.log").exists());
    let later = now + StdDuration::from_secs(31 * 24 * 3600);
    assert_eq!(prune_logs(&dir, "hub_", 10, LOG_DAYS, later), 3, "past 30 days they all go");
    assert!(dir.join("hub.log").exists());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn clearing_server_logs_skips_the_live_ones_and_crash_reports_are_separate() {
    let dir = scratch("server-logs");
    fs::create_dir_all(dir.join("Archive")).unwrap();
    for name in [
        "ShooterGame.log",
        "ShooterGame_2.log",
        "Other.log",
        "a.crashstack",
        "Archive/ShooterGame-backup-1.log",
    ] {
        fs::write(dir.join(name), "12345").unwrap();
    }
    let old = old_server_logs(&dir);
    assert_eq!(old.len(), 2);
    assert_eq!(remove_files(&old), (2, 10));
    assert!(dir.join("ShooterGame.log").exists() && dir.join("a.crashstack").exists());
    assert_eq!(crash_logs(&dir).len(), 1);
    let _ = fs::remove_dir_all(dir);
}
