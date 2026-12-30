#[test]
fn save_restore_never_places_archive_programs_in_the_installed_plugin_tree() {
    let dir = crate::paths::TestDir::new("plugin-restore");
    let game = dir.join("ShooterGame");
    let saved = game.join("Saved");
    let targets = Targets {
        map: "Map".into(),
        save_games: saved.join("SaveGames"),
        saves: saved.join("SavedArks"),
        ini: saved.join("Config/WindowsServer"),
        cluster: dir.join("Cluster"),
        cluster_id: "Demo".into(),
        owner: String::new(),
        others: None,
    };
    let plugin = game.join("Binaries/Win64/ArkApi/Plugins/Shop/Shop.dll");
    fs::create_dir_all(plugin.parent().unwrap()).unwrap();
    fs::create_dir_all(&targets.saves).unwrap();
    fs::write(&plugin, b"existing").unwrap();
    let archive = dir.join("world.zip");
    for name in [
        "ShooterGame/Binaries/Win64/ArkApi/Plugins/Shop/Shop.dll",
        "../../Binaries/Win64/ArkApi/Plugins/Shop/Shop.dll",
        "SaveGames/../../Binaries/Win64/ArkApi/Plugins/Shop/Shop.dll",
    ] {
        zip_of(&archive, [(name, b"replacement")], None, zip_options());
        for pick in [Pick::Everything, Pick::One(name.to_string()), Pick::ModData] {
            let _ = restore(&archive, &targets, &pick);
            assert_eq!(fs::read(&plugin).unwrap(), b"existing");
        }
    }
}

#[test]
fn extract_and_restore_preserve_unrelated_part_siblings() {
    let root = scratch("part-restore");
    let dest = root.join("out");
    fs::create_dir_all(&dest).unwrap();
    let file = dest.join("Map.ark");
    let unrelated = dest.join("Map.ark.part");
    fs::write(&unrelated, b"unrelated").unwrap();
    let zip_path = root.join("archive.zip");
    zip_of(&zip_path, [("Map.ark", b"zip")], None, zip_options());
    extract(&zip_path, &dest, |_| false).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"zip");
    assert_eq!(fs::read(&unrelated).unwrap(), b"unrelated");
    replace_file(&mut &b"restore"[..], &file, None).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"restore");
    assert_eq!(fs::read(&unrelated).unwrap(), b"unrelated");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_settings_backups_note_moves_is_deleted_and_pruned_with_it() {
    let root = scratch("note-with-zip");
    let (from, to) = (root.join("from"), root.join("to"));
    let folder = from.join(SETTINGS_FOLDER);
    fs::create_dir_all(&folder).unwrap();
    let zip = |day: u32| folder.join(format!("ConfigBackup_2026-01-{day:02}_00-00-00.zip"));
    for day in [1, 2, 3] {
        fs::write(zip(day), "zip").unwrap();
        fs::write(settings_queue_note(&zip(day)), "note").unwrap();
    }
    // Moving the backups takes each note along.
    assert_eq!(move_all(&from, &to).unwrap(), 3);
    let folder = to.join(SETTINGS_FOLDER);
    let zip = |day: u32| folder.join(format!("ConfigBackup_2026-01-{day:02}_00-00-00.zip"));
    assert!(!settings_queue_note(&from.join(SETTINGS_FOLDER).join("ConfigBackup_2026-01-01_00-00-00.zip")).exists());
    assert!((1..=3).all(|day| settings_queue_note(&zip(day)).is_file()));
    // Pruning the oldest takes its note too.
    assert_eq!(prune_settings(&folder, 2), 1);
    assert!(!zip(1).exists() && !settings_queue_note(&zip(1)).exists());
    assert!(settings_queue_note(&zip(2)).exists());
    // Deleting goes zip first: a zip that can't be deleted keeps its note.
    fs::remove_file(zip(3)).unwrap();
    fs::create_dir(zip(3)).unwrap();
    fs::write(zip(3).join("blocker"), "x").unwrap();
    assert!(remove_backup_file(&zip(3)).is_err());
    assert!(
        settings_queue_note(&zip(3)).exists(),
        "the backup is still there, so its note must stay"
    );
    delete_backup_file(&folder, &zip(2)).unwrap();
    assert!(!settings_queue_note(&zip(2)).exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_orphan_note_never_attaches_to_a_backup_that_takes_its_name() {
    let root = scratch("orphan-note");
    let (from, to) = (root.join("from"), root.join("to"));
    let (old, new) = (from.join(SETTINGS_FOLDER), to.join(SETTINGS_FOLDER));
    fs::create_dir_all(&old).unwrap();
    fs::create_dir_all(&new).unwrap();
    let name = "ConfigBackup_2026-01-01_00-00-00.zip";
    fs::write(old.join(name), "zip").unwrap();
    // The destination holds a note left by a backup of the same name that is long gone.
    fs::write(settings_queue_note(&new.join(name)), "orphan").unwrap();
    assert_eq!(move_all(&from, &to).unwrap(), 1);
    assert!(new.join(name).is_file());
    assert!(
        !settings_queue_note(&new.join(name)).exists(),
        "a backup that had no note must not get someone else's"
    );
    // A new backup takes a name that an orphan note already has.
    let ini = root.join("ini");
    fs::create_dir_all(&ini).unwrap();
    let files: Vec<(&str, PathBuf)> = ["Game.ini", "GameUserSettings.ini"].iter().map(|n| (*n, ini.join(n))).collect();
    files.iter().for_each(|(_, p)| fs::write(p, "x").unwrap());
    let now = Local::now();
    for seconds in 0..10 {
        fs::write(
            settings_queue_note(&new.join(settings_name(now + Duration::seconds(seconds)))),
            "orphan",
        )
        .unwrap();
    }
    let made = create_settings(&files, &new, 10).unwrap().unwrap();
    assert!(!settings_queue_note(&made).exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_queue_note_stays_out_of_a_server_copy() {
    let install = scratch("own-note");
    let saved = install.join("ShooterGame").join("Saved");
    fs::create_dir_all(&saved).unwrap();
    let note = saved.join("ServerSettings-one.queue.json");
    fs::write(&note, "sealed").unwrap();
    fs::write(saved.join("ServerSettings-one.queueing.json"), "a user's own").unwrap();
    assert_eq!(own_files(&install, &["one".to_string()]), std::slice::from_ref(&note));
    // A sibling's note, or one an earlier version left without any id, is as private as the source's own.
    let sibling = saved.join("ServerSettings-two.queue.json");
    let plain = saved.join("ServerSettings.queue.json");
    fs::write(&sibling, "sealed").unwrap();
    fs::write(&plain, "{}").unwrap();
    let mut found = own_files(&install, &["one".to_string()]);
    found.sort();
    let mut want = vec![note, plain, sibling];
    want.sort();
    assert_eq!(found, want);
    fs::remove_dir_all(install).unwrap();
}

#[test]
fn no_launch_record_goes_with_a_server_copy() {
    let install = scratch("own-launch");
    let saved = install.join("ShooterGame").join("Saved");
    fs::create_dir_all(&saved).unwrap();
    let server = crate::config::Server {
        folder: install.to_string_lossy().into_owned(),
        endpoint: "one".into(),
        ..crate::config::Server::default()
    };
    let mine = crate::launch::launch_record(&server).unwrap();
    let twins = saved.join("ServerHubLaunch-twin.txt");
    for file in [&mine, &twins] {
        fs::write(file, "sealed").unwrap();
    }
    let mut found = own_files(&install, &["one".to_string()]);
    found.sort();
    let mut wanted = vec![mine, twins];
    wanted.sort();
    assert_eq!(found, wanted, "the copy's source's, and a twin sharing the install's");
    fs::remove_dir_all(install).unwrap();
}

use super::*;

/// With HUB_DRILL_WORLD set, read a stopped disposable map and leave the verified
/// copy under a unique name in TEMP for a second ASA boot. Never restore in place.
#[cfg(feature = "desktop")]
#[test]
fn world_backup_verification_restore_and_undo_drill() {
    use std::io::BufReader;
    let root = crate::paths::TestDir::new("world-drill");
    let source = root.join("source");
    let saved = root.join("ShooterGame/Saved");
    let targets = Targets {
        map: "Dragontopia_WP".into(),
        save_games: saved.join("SaveGames"),
        saves: saved.join("SavedArks/Dragontopia_WP"),
        ini: saved.join("Config/WindowsServer"),
        cluster: root.join("Cluster"),
        cluster_id: String::new(),
        owner: "drill".into(),
        others: None,
    };
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&targets.saves).unwrap();
    let name = "Dragontopia_WP.ark";
    let original = source.join(name);
    let supplied = std::env::var_os("HUB_DRILL_WORLD");
    if let Some(path) = &supplied {
        let path = Path::new(path);
        assert_eq!(path.file_name().unwrap(), name);
        let check = || {
            for suffix in ["-journal", "-wal", "-shm"] {
                assert!(
                    !sidecar_path(path, suffix).try_exists().unwrap(),
                    "Stop ASA and check the save first"
                );
            }
            let info = fs::metadata(path).unwrap();
            (info.len(), info.modified().unwrap())
        };
        let before = check();
        assert!(before.0 > 0);
        assert_eq!(fs::copy(path, &original).unwrap(), before.0);
        assert_eq!(check(), before, "Source changed during the copy");
    } else {
        fs::write(&original, b"synthetic world").unwrap();
    }
    let what = Contents {
        before_update: None,
        map: targets.map.clone(),
        advanced: false,
        profiles: false,
        cluster: None,
        settings: vec![],
        mods: vec![],
        save_games: None,
        server: None,
    };
    let made = create_made_owned(&source, &root.join("archive"), true, &what, false, &targets.owner).unwrap();
    assert!(made.failed.is_empty() && made.links.is_empty());
    let job = crate::offsite::ClientArchiveTest::start(&made.path, String::new(), &targets.map, &targets.owner).unwrap();
    let start = std::time::Instant::now();
    let (failed, report) = loop {
        if let Some(answer) = job.poll() {
            break answer;
        }
        assert!(start.elapsed() < StdDuration::from_secs(180));
        thread::sleep(StdDuration::from_millis(20));
    };
    assert!(
        !failed && report.contains("Archive verified") && report.contains("Owner matches"),
        "{report}"
    );
    let world = targets.saves.join(name);
    let survivor = targets.saves.join("example.arkprofile");
    fs::write(&world, b"prior version").unwrap();
    fs::write(&survivor, b"untouched").unwrap();
    assert_eq!(restore(&made.path, &targets, &Pick::World).unwrap(), 1);
    let mut before = BufReader::new(File::open(&original).unwrap());
    let mut after = BufReader::new(File::open(&world).unwrap());
    let mut block = [0; 8192];
    let mut restored = [0; 8192];
    loop {
        let n = before.read(&mut block).unwrap();
        if n == 0 {
            break;
        }
        after.read_exact(&mut restored[..n]).unwrap();
        assert!(block[..n] == restored[..n]);
    }
    assert_eq!(after.read(&mut restored).unwrap(), 0);
    drop(after);
    assert_eq!(fs::read(&survivor).unwrap(), b"untouched");
    if supplied.is_some() {
        let export = format!("drill-{}.ark", crate::config::new_id());
        let mut out = File::create_new(std::env::temp_dir().join(&export)).unwrap();
        let bytes = std::io::copy(&mut File::open(&world).unwrap(), &mut out).unwrap();
        out.sync_all().unwrap();
        println!("{report} Restored and byte-compared {bytes} world bytes. Exported {export}");
    }
    undo_restore(&targets).unwrap();
    assert_eq!(fs::read(&world).unwrap(), b"prior version");
    assert_eq!(fs::read(&survivor).unwrap(), b"untouched");
    assert!(!can_undo(&targets));
}

#[test]
fn only_names_a_backup_of_this_map_makes_are_its_own() {
    let zip = |name: &str| own_file(name, "Map").map(|(_, zip)| zip);
    assert_eq!(zip("Map_01.01.2026_10.00.00.zip"), Some(true));
    assert_eq!(zip("map_01.01.2026_10.00.00_Manual.zip"), Some(true), "any case, manual too");
    assert_eq!(zip("Map_2026-01-01_10-00-00.zip"), Some(true), "ISO-style archive name");
    assert_eq!(zip("Map_01.01.2026_10.00.00.3.part"), Some(false));
    assert_eq!(zip("Map_01.01.2026_10.00.00_Manual.3.copy.tmp"), Some(false));
    for other in [
        "Map_Event_01.01.2026_10.00.00.zip",
        "Map_Other_01.01.2026_10.00.00.0.part",
        "MapX_01.01.2026_10.00.00.zip",
        "Map_01.01.2026_10.00.00.part",
        "Map_01.01.2026_10.00.00.x.part",
        "Map_01.01.2026_10.00.00.zip.bak",
        "Map_.zip",
    ] {
        assert_eq!(zip(other), None, "{other}");
    }
    let dir = scratch("newest");
    for name in [
        "Map_01.01.2026_10.00.00.zip",
        "Map_Event_05.01.2026_10.00.00.zip",
        "Map_02.01.2026_10.00.00.0.part",
        "Other_09.01.2026_10.00.00.zip",
    ] {
        fs::write(dir.join(name), "x").unwrap();
    }
    assert_eq!(
        newest_of_map(&dir, "Map").map(|at| at.format(STAMP).to_string()).as_deref(),
        Some("01.01.2026_10.00.00")
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn only_a_missing_root_is_an_unused_folder() {
    let gone = io::Error::from(io::ErrorKind::NotFound);
    assert!(missing_root_only(true, &gone));
    assert!(
        !missing_root_only(false, &gone),
        "a part going missing inside an existing folder is an error"
    );
    assert!(!missing_root_only(true, &io::Error::from(io::ErrorKind::PermissionDenied)));
}

#[test]
fn a_world_copy_rejects_a_journal_that_appears_during_the_read() {
    let dir = scratch("world-copy-journal");
    let world = dir.join("Map.ark");
    fs::write(&world, "world").unwrap();
    let mut temp = File::create(dir.join("copy")).unwrap();
    let error = copy_world(&world, &mut temp, |file, temp| {
        let n = io::copy(file, temp)?;
        fs::write(dir.join("Map.ark-journal"), "saving")?;
        Ok(n)
    })
    .unwrap_err();
    assert!(error.to_string().contains("a world save is in progress"));
    drop(temp);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_completed_world_write_during_copy_still_invalidates_the_snapshot() {
    let dir = scratch("world-copy-rewritten");
    let world = dir.join("Map.ark");
    let journal = dir.join("Map.ark-journal");
    fs::write(&world, "world").unwrap();
    let mut temp = File::create(dir.join("copy")).unwrap();
    let error = copy_world(&world, &mut temp, |file, temp| {
        let read = io::copy(file, temp)?;
        fs::write(&journal, "saving")?;
        fs::write(&world, "another world")?;
        fs::remove_file(&journal)?;
        Ok(read)
    })
    .unwrap_err();
    assert!(error.to_string().contains("changed during the copy"));
    assert!(!journal.exists());
    drop(temp);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn backup_staging_names_never_truncate_existing_files() {
    let dir = scratch("backup-staging-names");
    let target = dir.join("Map.zip");
    let previous_copy = target.with_extension("0.copy.tmp");
    let previous_archive = target.with_extension("1.part");
    fs::write(&previous_copy, "old scratch").unwrap();
    fs::write(&previous_archive, "old archive").unwrap();
    let (partial, copy, archive, scratch) = backup_scratch(&target, [0, 1, 2]).unwrap();
    assert_eq!(partial, target.with_extension("2.part"));
    assert_eq!(copy, target.with_extension("2.copy.tmp"));
    assert!(!target.with_extension("0.part").exists());
    assert_eq!(fs::read_to_string(previous_copy).unwrap(), "old scratch");
    assert_eq!(fs::read_to_string(previous_archive).unwrap(), "old archive");
    drop((archive, scratch));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn wipe_backup_holds_every_saved_file() {
    let dir = scratch("wipe-manifest");
    let saves = dir.join("saves");
    fs::create_dir_all(saves.join("Sub")).unwrap();
    fs::write(saves.join("Map.ark"), "world").unwrap();
    fs::write(saves.join("keeper_04.11.2026_10.15.00.arkprofile"), "keeper").unwrap();
    fs::write(saves.join("Map.arkrbf"), "rollback").unwrap();
    fs::write(saves.join("Sub").join("notes.tmp"), "n").unwrap();
    fs::write(saves.join("old.zip"), "zip").unwrap();
    let made = create_made(&saves, &saves, true, &only_world("Map"), true).unwrap();
    assert!(made.failed.is_empty(), "{:?}", made.failed);
    let names = entries(&made.path).unwrap();
    for name in ["Map.ark", "keeper_04.11.2026_10.15.00.arkprofile", "Map.arkrbf", "Sub/notes.tmp"] {
        assert!(names.contains(&name.to_string()), "{name} in {names:?}");
        assert!(made.archived.contains(&saves.join(name)), "{name} listed");
    }
    assert!(!names.iter().any(|n| n.ends_with(".zip")), "no archive goes in: {names:?}");
    assert!(verify_archived(&made.path, &saves, &made.archived).is_ok());
    fs::write(saves.join("Map.ark"), "a changed world").unwrap();
    assert!(
        verify_archived(&made.path, &saves, &made.archived).is_err(),
        "a file changed since must not pass"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn another_maps_world_is_not_this_ones() {
    let dir = scratch("other-world");
    let saves = dir.join("saves");
    fs::create_dir_all(&saves).unwrap();
    fs::write(saves.join("Other.ark"), "another world").unwrap();
    let advanced = Contents {
        before_update: None,
        advanced: true,
        profiles: true,
        ..only_world("Map")
    };
    assert!(create(&saves, &dir.join("out"), false, &advanced).is_err(), "no Map.ark, no backup");
    fs::write(saves.join("Map.ark"), "").unwrap();
    assert!(
        create(&saves, &dir.join("out"), false, &advanced).is_err(),
        "an empty Map.ark is no world"
    );
    fs::write(saves.join("Map.ark"), "world").unwrap();
    assert!(create(&saves, &dir.join("out"), false, &advanced).unwrap().1.is_empty());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn retention_only_prunes_this_maps_whole_backups() {
    let dir = scratch("retention-owner");
    for name in [
        "Notes_01.01.2020_10.00.00.zip",
        "Map_01.01.2021_10.00.00.zip",
        "Map_01.01.2022_10.00.00.zip",
        "Map_Incomplete_01.01.2023_10.00.00.zip",
        "Other_01.01.2019_10.00.00.zip",
    ] {
        fs::write(dir.join(name), "x").unwrap();
    }
    for name in ["Map_01.01.2021_10.00.00.zip", "Map_01.01.2022_10.00.00.zip"] {
        real_zip(&dir.join(name));
    }
    let made = dir.join("Map_01.01.2024_10.00.00.zip");
    real_zip(&made);
    assert_eq!(prune_simple(&dir, "Map", 2, &made).unwrap(), 1);
    assert!(!dir.join("Map_01.01.2021_10.00.00.zip").exists(), "the oldest whole one goes");
    for kept in [
        "Notes_01.01.2020_10.00.00.zip",
        "Other_01.01.2019_10.00.00.zip",
        "Map_Incomplete_01.01.2023_10.00.00.zip",
        "Map_01.01.2022_10.00.00.zip",
    ] {
        assert!(dir.join(kept).exists(), "{kept} stays");
    }
    let none = Retention {
        keep_all_hours: 0,
        per_day_days: 0,
        per_day: 1,
        daily_days: 0,
    };
    prune_tiered(&dir, "Map", &none, 60, &made).unwrap();
    assert!(
        made.exists() && dir.join("Notes_01.01.2020_10.00.00.zip").exists() && dir.join("Map_Incomplete_01.01.2023_10.00.00.zip").exists()
    );
    assert!(
        !dir.join("Map_01.01.2022_10.00.00.zip").exists(),
        "tiers prune this map's whole backups"
    );
    let _ = fs::remove_dir_all(dir);
}

/// A small zip that opens, as a finished backup does.
fn real_zip(path: &Path) {
    zip_of(path, [("Map.ark", b"world")], None, zip_options());
}

#[cfg(windows)]
#[test]
fn the_older_delete_request_takes_a_read_only_save() {
    assert_eq!(std::mem::size_of::<BasicInfo>(), 40, "FILE_BASIC_INFO's size");
    let dir = scratch("older-delete");
    let (save, changed) = (dir.join("ro.arkprofile"), dir.join("changed.arkprofile"));
    for path in [&save, &changed] {
        fs::write(path, "abc").unwrap();
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(path, permissions).unwrap();
    }
    let crc = crc32fast::hash(b"abc");
    // As on FAT or exFAT, where only the older request is known and it refuses read-only files.
    assert!(remove_through_handle(&save, 3, crc, false).unwrap());
    assert!(!save.exists());
    assert!(!remove_through_handle(&changed, 3, crc ^ 1, false).unwrap(), "a changed file stays");
    assert!(
        fs::metadata(&changed).unwrap().permissions().readonly(),
        "and keeps its read-only mark"
    );
    let mut permissions = fs::metadata(&changed).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    fs::set_permissions(&changed, permissions).unwrap();
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_world_that_doesnt_read_back_is_no_backup() {
    let dir = scratch("world-read-back");
    let zip_path = dir.join("Map_01.01.2024_10.00.00.0.part");
    let content = b"world-bytes-that-are-easy-to-find";
    crate::backup::zip_of(
        &zip_path,
        [("map.ARK", content)],
        None,
        SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
    );
    assert!(world_reads_back(&zip_path, "Map").is_ok(), "any case of the world's name");
    assert!(world_reads_back(&zip_path, "Other").is_err(), "another map's world is missing");
    // One byte of the stored world flipped: the directory still opens, the world doesn't read back.
    let mut bytes = fs::read(&zip_path).unwrap();
    let at = bytes.windows(content.len()).position(|w| w == content).unwrap();
    bytes[at + 3] ^= 0xff;
    fs::write(&zip_path, &bytes).unwrap();
    assert!(zip::ZipArchive::new(File::open(&zip_path).unwrap()).is_ok());
    assert!(world_reads_back(&zip_path, "Map").is_err());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_damaged_backup_takes_no_whole_ones_place() {
    let dir = scratch("retention-damaged");
    let (old, damaged, made) = (
        dir.join("Map_01.01.2021_10.00.00.zip"),
        dir.join("Map_01.01.2022_10.00.00.zip"),
        dir.join("Map_01.01.2024_10.00.00.zip"),
    );
    real_zip(&old);
    real_zip(&made);
    fs::write(&damaged, &fs::read(&made).unwrap()[..20]).unwrap();
    assert_eq!(prune_simple(&dir, "Map", 2, &made).unwrap(), 0, "the cut-short zip holds no slot");
    assert!(old.exists() && damaged.exists() && made.exists(), "and isn't deleted either");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_same_size_rewrite_is_not_the_backed_up_file() {
    let dir = scratch("wipe-crc");
    let saves = dir.join("saves");
    fs::create_dir_all(&saves).unwrap();
    fs::write(saves.join("Map.ark"), "world one").unwrap();
    let made = create_made(&saves, &dir.join("out"), true, &only_world("Map"), true).unwrap();
    assert!(verify_archived(&made.path, &saves, &made.archived).is_ok());
    fs::write(saves.join("Map.ark"), "world two").unwrap();
    assert!(
        verify_archived(&made.path, &saves, &made.archived).is_err(),
        "same length, other content"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn nothing_below_the_backup_folder_goes_in() {
    let dir = scratch("output-subtree");
    let saves = dir.join("saves");
    let mods = dir.join("SaveGames");
    fs::create_dir_all(&saves).unwrap();
    fs::create_dir_all(mods.join("Backups").join("nested")).unwrap();
    fs::create_dir_all(mods.join("sub")).unwrap();
    fs::write(saves.join("Map.ark"), "world").unwrap();
    fs::write(mods.join("Mod.sav"), "mod").unwrap();
    fs::write(mods.join("sub").join("data.sav"), "d").unwrap();
    fs::write(mods.join("Backups").join("nested").join("notes.txt"), "n").unwrap();
    real_zip(&mods.join("Backups").join("nested").join("earlier.zip"));
    let what = Contents {
        before_update: None,
        save_games: Some(mods.clone()),
        ..only_world("Map")
    };
    let (below, _) = create(&saves, &mods.join("Backups"), false, &what).unwrap();
    let mut names = entries(&below).unwrap();
    names.sort_unstable();
    assert_eq!(
        names,
        ["Map.ark", "SaveGames/Mod.sav", "SaveGames/sub/data.sav"],
        "the backup folder is left out whole"
    );
    // Backups written into the copied folder itself: what backups leave goes at any depth.
    real_zip(&mods.join("sub").join("older.zip"));
    let (same, _) = create(&saves, &mods, false, &what).unwrap();
    let names = entries(&same).unwrap();
    assert!(!names.iter().any(|n| n.ends_with(".zip")), "{names:?}");
    assert!(names.contains(&"SaveGames/sub/data.sav".to_string()), "{names:?}");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_damaged_mod_list_is_refused() {
    let dir = scratch("mod-list");
    let backup = |text: &str| {
        let path = dir.join(format!("b{}.zip", text.len()));
        zip_of(&path, [("Map.mods", text)], None, zip_options());
        path
    };
    assert_eq!(mod_list(&backup("12\r\n34\n")).unwrap(), Some(vec![12, 34]));
    for bad in ["12\nnot-a-mod", "x\ny\nz!", "\n \n", "0"] {
        assert!(mod_list(&backup(bad)).is_err(), "{bad:?}");
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_backup_never_holds_earlier_backups() {
    let dir = scratch("output-inside");
    let saves = dir.join("saves");
    let mods = dir.join("SaveGames");
    let out = mods.join("Backups");
    fs::create_dir_all(&saves).unwrap();
    fs::create_dir_all(out.join(PLAYER_FOLDER)).unwrap();
    fs::write(saves.join("Map.ark"), "world").unwrap();
    fs::write(mods.join("Mod.sav"), "mod").unwrap();
    fs::write(out.join(PLAYER_FOLDER).join("note.txt"), "p").unwrap();
    let what = Contents {
        before_update: None,
        save_games: Some(mods.clone()),
        ..only_world("Map")
    };
    create(&saves, &out, false, &what).unwrap();
    let (second, failed) = create(&saves, &out, false, &what).unwrap();
    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!(
        entries(&second).unwrap(),
        ["Map.ark", "SaveGames/Mod.sav"],
        "nothing from the backup folder"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn player_retention_keeps_a_useful_profile() {
    let dir = scratch("player-retention");
    let (saves, backups) = (dir.join("saves"), dir.join("players"));
    fs::create_dir_all(&saves).unwrap();
    fs::write(profile_file(&saves, "42"), "character").unwrap();
    let good = create_player(&saves, &backups, "connect", "Rex", "42", 1).unwrap().unwrap();
    fs::write(profile_file(&saves, "42"), "").unwrap();
    assert!(
        create_player(&saves, &backups, "disconnect", "Rex", "42", 1).is_err(),
        "an empty profile is not backed up"
    );
    assert!(good.exists(), "the useful zip stays");
    // After the clock went back, the zip just made looks older than the rest, yet stays.
    let at = |stamp: &str| {
        Local
            .from_local_datetime(&NaiveDateTime::parse_from_str(stamp, PLAYER_STAMP).unwrap())
            .earliest()
    };
    let zip = |name: &str, stamp: &str| PlayerBackup {
        path: dir.join(name),
        status: "connect".into(),
        at: at(stamp),
        name: "Rex".into(),
        id: "42".into(),
    };
    let all = [zip("newer.zip", "20260102000000"), zip("made.zip", "20260101000000")];
    assert_eq!(
        player_zips_to_prune(&all, "42", 1, Some(&dir.join("made.zip"))),
        [dir.join("newer.zip")]
    );
    assert_eq!(
        player_zips_to_prune(&all, "42", 2, Some(&dir.join("made.zip"))),
        Vec::<PathBuf>::new()
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn old_half_made_files_are_cleared_but_zips_and_recent_ones_stay() {
    let dir = scratch("stale-parts");
    // Ours (one manual), then a zip, a mod's own file, another map's and odd near misses.
    let names = [
        "Map_01.01.2026_10.00.00.0.part",
        "Map_01.01.2026_10.00.00_Manual.12.copy.tmp",
        "Map_01.01.2026_10.00.00.zip",
        "checkpoint.part",
        "Other_01.01.2026_10.00.00.0.part",
        "Map_01.01.2026_10.00.00.part",
        "Map_notastamp.0.part",
        "Map_Other_01.01.2026_10.00.00.0.part",
    ];
    for name in names {
        fs::write(dir.join(name), "x").unwrap();
    }
    fs::create_dir_all(dir.join("Map_01.01.2026_10.00.00.1.part")).unwrap();
    let copy = dir.join(names[1]);
    let mut permissions = fs::metadata(&copy).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&copy, permissions).unwrap();
    let now = std::time::SystemTime::now();
    assert_eq!(
        remove_stale_parts(&dir, "Map", now),
        0,
        "too new: a backup may still be writing them"
    );
    assert_eq!(
        remove_stale_parts(&dir, "Map", now + StdDuration::from_secs(2 * 60 * 60)),
        0,
        "a long backup may still be writing them"
    );
    assert_eq!(
        remove_stale_parts(&dir, "Map", now + StdDuration::from_secs(25 * 60 * 60)),
        2,
        "the read-only copy goes too"
    );
    assert!(!dir.join(names[0]).exists() && !copy.exists());
    assert!(
        names[2..].iter().all(|name| dir.join(name).exists()),
        "zips and files not made by a backup stay"
    );
    assert!(dir.join("Map_01.01.2026_10.00.00.1.part").is_dir(), "folders are never touched");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn publishing_a_move_cannot_replace_an_archive_created_after_preflight() {
    let root = crate::paths::own_dir("backup-publish");
    let from = root.0.join("original.zip");
    let to = root.0.join("new.zip");
    fs::write(&from, b"original").unwrap();
    fs::write(&to, b"occupied").unwrap();
    assert_eq!(move_one(&from, &to, false).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&from).unwrap(), b"original");
    assert_eq!(fs::read(&to).unwrap(), b"occupied");
}

#[test]
fn moving_backups_keeps_both_copies_when_a_name_already_exists() {
    let dir = scratch("backup-collision");
    let from = dir.join("from");
    let to = dir.join("to");
    fs::create_dir_all(&from).unwrap();
    fs::create_dir_all(&to).unwrap();
    let name = "Map_01.11.2026_12.00.00_Manual.zip";
    fs::write(from.join(name), b"original backup").unwrap();
    fs::write(to.join(name), b"existing backup").unwrap();
    assert_eq!(move_all(&from, &to).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(from.join(name)).unwrap(), b"original backup");
    assert_eq!(fs::read(to.join(name)).unwrap(), b"existing backup");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_player_is_found_across_backups_newest_first() {
    let dir = scratch("find");
    for (stamp, files) in [
        ("01.01.2026_10.00.00", vec!["abc123.arkprofile", "555.arktribe"]),
        ("02.01.2026_10.00.00", vec!["abc123.arkprofile", "abc123.profilebak"]),
        ("03.01.2026_10.00.00", vec!["other.arkprofile"]),
    ] {
        let path = dir.join(format!("TheIsland_WP_{stamp}.zip"));
        zip_of(&path, files.into_iter().map(|name| (name, b"data")), None, zip_options());
    }
    fs::write(dir.join("TheIsland_WP_04.01.2026_10.00.00.zip"), b"not a zip").unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    let search = find_player(&dir, &dir, &["abc123".to_string()], &stop);
    assert_eq!(search.unreadable, 1);
    assert_eq!(
        search.found.iter().map(|f| f.when.format("%d").to_string()).collect::<Vec<_>>(),
        ["02", "01"],
        "the .profilebak copy can't be picked"
    );
    assert_eq!(search.found[0].size, 4);
    assert_eq!(find_player(&dir, &dir, &["555".to_string()], &stop).found[0].file, "555.arktribe");
    assert!(
        find_player(&dir, &dir, &[String::new()], &stop).found.is_empty(),
        "a player with no ID mustn't match everything"
    );
    // A search whose pop-up has gone reads no more backups.
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let stopped = find_player(&dir, &dir, &["abc123".to_string()], &stop);
    assert!(stopped.found.is_empty() && stopped.cut_short);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_search_tells_a_folder_it_cannot_read_from_an_empty_one() {
    let dir = scratch("find-unreadable");
    let stop = std::sync::atomic::AtomicBool::new(false);
    let look = |dir: &Path, base: &Path| find_player(dir, base, &["abc123".to_string()], &stop);

    assert_eq!(look(&dir, &dir).looked, Looked::Whole, "read, with nothing in it");
    assert_eq!(
        look(&dir.join("TheIsland_WP"), &dir).looked,
        Looked::NoFolder,
        "no backup was made yet"
    );
    assert_eq!(
        look(Path::new("Backups"), Path::new("")).looked,
        Looked::NoFolder,
        "no folder chosen"
    );
    // Windows says which drive a folder is on, so one that is there tells a folder never made from a drive that is away.
    let chosen = dir.join("chosen");
    let never = if cfg!(windows) { Looked::NoFolder } else { Looked::Closed };
    assert_eq!(look(&chosen.join("TheIsland_WP"), &chosen).looked, never);
    #[cfg(windows)]
    {
        let free = (b'D'..=b'Z')
            .map(|letter| format!("{}:\\", letter as char))
            .find(|root| !Path::new(root).exists());
        let away = PathBuf::from(free.expect("a free drive letter")).join("Backups");
        assert_eq!(look(&away.join("TheIsland_WP"), &away).looked, Looked::Closed, "its drive is away");
    }

    // Its Saved folder was put on another drive, which is away.
    let (install, moved) = (dir.join("install"), dir.join("moved"));
    fs::create_dir_all(&install).unwrap();
    fs::create_dir_all(&moved).unwrap();
    let saved = install.join("Saved");
    #[cfg(windows)]
    assert!(crate::paths::junction(&saved, &moved));
    #[cfg(not(windows))]
    std::os::unix::fs::symlink(&moved, &saved).unwrap();
    let backups = saved.join("SavedArks").join("TheIsland_WP");
    assert_eq!(look(&backups, &install).looked, Looked::NoFolder, "none made there yet");
    fs::remove_dir(&moved).unwrap();
    assert_eq!(look(&backups, &install).looked, Looked::Closed, "the link leads nowhere");

    let file = dir.join("file");
    fs::write(&file, b"no folder").unwrap();
    let closed = look(&file, &dir);
    assert!(closed.looked == Looked::Closed && !closed.why.is_empty() && closed.found.is_empty());
    assert_eq!(look(&file, Path::new("")).looked, Looked::Closed);

    let zip = dir.join("TheIsland_WP_01.01.2026_10.00.00.zip");
    zip_of(&zip, [("abc123.arkprofile", b"data")], None, zip_options());
    let entries = fs::read_dir(&dir).unwrap().chain([Err(io::Error::other("the share went away"))]);
    let partly = find_player_in(&dir, entries, &["abc123".to_string()], &stop, |_| true);
    assert_eq!(
        (partly.found.len(), partly.looked, partly.why.as_str()),
        (1, Looked::Partly, "the share went away")
    );
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_backup_list_tells_a_link_that_leads_nowhere_from_a_folder_never_made() {
    let dir = scratch("list-broken-link");
    let (install, moved) = (dir.join("install"), dir.join("moved"));
    fs::create_dir_all(&install).unwrap();
    fs::create_dir_all(&moved).unwrap();
    let saved = install.join("Saved");
    #[cfg(windows)]
    assert!(crate::paths::junction(&saved, &moved));
    #[cfg(not(windows))]
    std::os::unix::fs::symlink(&moved, &saved).unwrap();
    let failures = |folder: &Path| {
        let mut said = 0;
        assert!(list_sized_reporting(folder, &install, |_| said += 1).is_empty());
        said
    };
    let backups = saved.join("SavedArks").join("TheIsland_WP");
    assert_eq!(failures(&backups), 0, "none made there yet");
    fs::remove_dir(&moved).unwrap();
    assert_eq!(failures(&backups), 1, "its drive is away");
    assert_eq!(failures(&saved), 1, "the link itself");
    // Nor does it say that a world noted as the server started was never backed up.
    assert!(look(&backups, &install, "TheIsland_WP", "alpha", None, None.into()).is_none());
    assert_eq!(failures(&install.join("Other").join("TheIsland_WP")), 0, "never made");
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn tribes_and_profiles_can_be_restored_apart() {
    assert!(would_restore("1.arktribe", &Pick::Tribes) && !would_restore("1.arktributetribe", &Pick::Tribes));
    assert!(would_restore("1.arktributetribe", &Pick::Tributes) && !would_restore("1.arkprofile", &Pick::Tributes));
    assert!(would_restore("1.arkprofile", &Pick::Profiles) && !would_restore("1.arktribe", &Pick::Profiles));
}

#[test]
fn one_player_or_tribe_comes_back_with_its_spare() {
    let one = |file: &str| Pick::One(file.to_string());
    assert!(would_restore("1.profilebak", &one("1.arkprofile")) && would_restore("1.tribebak", &one("1.arktribe")));
    assert!(!would_restore("2.profilebak", &one("1.arkprofile")) && !would_restore("1.tribebak", &one("1.arkprofile")));
    assert!(!would_restore("1.profilebak", &one("1.arktributetribe")));
}

#[test]
fn server_settings_are_kept_apart_from_the_other_restores() {
    let dir = scratch("setup");
    let (saves, folder) = (dir.join("saves"), dir.join("backups"));
    fs::create_dir_all(&saves).unwrap();
    fs::write(saves.join("Map.ark"), "world").unwrap();
    fs::write(saves.join(SETTINGS_FILE), "left over from a crash").unwrap();
    let what = Contents {
        before_update: None,
        save_games: None,
        map: "Map".into(),
        advanced: true,
        profiles: false,
        cluster: None,
        settings: vec![],
        mods: vec![],
        server: Some("saved".into()),
    };
    let (backup, failed) = create(&saves, &folder, true, &what).unwrap();
    assert!(failed.is_empty(), "a left over file mustn't be added twice");
    assert!(would_restore(SETTINGS_FILE, &Pick::ServerSetup));
    assert!(!would_restore(SETTINGS_FILE, &Pick::Everything));
    assert!(
        !would_restore("clusters/abc/123", &Pick::Everything),
        "shared cluster data only comes back on its own"
    );
    assert!(would_restore("clusters/abc/123", &Pick::Cluster));
    let targets = Targets {
        map: "Map".into(),
        save_games: dir.join("g"),
        saves: saves.clone(),
        ini: dir.join("i"),
        cluster: dir.join("c"),
        cluster_id: "abc".into(),
        owner: String::new(),
        others: None,
    };
    fs::write(targets.staged_settings(), "current").unwrap();
    assert_eq!(restore(&backup, &targets, &Pick::ServerSetup).unwrap(), 1);
    assert_eq!(fs::read_to_string(targets.staged_settings()).unwrap(), "saved");
    undo_restore(&targets).unwrap();
    assert_eq!(
        fs::read_to_string(targets.staged_settings()).unwrap(),
        "current",
        "undo brings back what was there"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn mod_data_and_the_mod_list_come_back_from_a_backup() {
    let dir = scratch("moddata");
    let (saves, data) = (dir.join("saves"), dir.join("SaveGames"));
    fs::create_dir_all(&saves).unwrap();
    fs::create_dir_all(data.join("Mod")).unwrap();
    fs::write(saves.join("Map.ark"), "world").unwrap();
    fs::write(data.join("Mod").join("data.bin"), "mod data").unwrap();
    let what = Contents {
        before_update: None,
        save_games: Some(data.clone()),
        map: "Map".into(),
        advanced: false,
        profiles: false,
        cluster: None,
        settings: Vec::new(),
        mods: vec![12, 34],
        server: None,
    };
    let (backup, failed) = create(&saves, &dir.join("backups"), true, &what).unwrap();
    assert!(failed.is_empty());
    assert_eq!(mod_list(&backup).unwrap(), Some(vec![12, 34]));
    fs::remove_dir_all(&data).unwrap();
    let targets = Targets {
        map: "Map".into(),
        save_games: data.clone(),
        saves: saves.clone(),
        ini: dir.join("ini"),
        cluster: dir.clone(),
        cluster_id: "abc".into(),
        owner: String::new(),
        others: None,
    };
    assert_eq!(
        restore(&backup, &targets, &Pick::Everything).unwrap(),
        1,
        "the usual restore leaves mod data alone"
    );
    assert!(!data.exists());
    assert_eq!(restore(&backup, &targets, &Pick::ModData).unwrap(), 1);
    assert_eq!(fs::read(data.join("Mod").join("data.bin")).unwrap(), b"mod data");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn reads_stamps_from_both_name_styles() {
    assert!(stamp_of(Path::new("TheIsland_WP_04.11.2026_10.15.00.zip")).is_some());
    assert!(stamp_of(Path::new("TheIsland_WP_04.11.2026_10.15.00_Manual.zip")).is_some());
    assert!(stamp_of(Path::new("notes.zip")).is_none());
}

#[test]
fn tiers_keep_recent_and_thin_out_older() {
    let now = Local::now();
    let items: Vec<_> = (0..240)
        .map(|h| (PathBuf::from(format!("{h}.zip")), now - Duration::hours(h)))
        .collect();
    let r = Retention {
        keep_all_hours: 24,
        per_day_days: 2,
        per_day: 4,
        daily_days: 3,
    };
    let delete = delete_set(&items, now, &r, 60);
    assert!(!delete.contains(&PathBuf::from("1.zip")));
    assert!(delete.contains(&PathBuf::from("239.zip")));
    assert_eq!(policy_maximum(&r, 60), 24 + 2 * 4 + 3);
    // The tiers alone can hold more than the maximum, so nothing past them survives here.
    let cutoff = now - Duration::hours(24) - Duration::days(5);
    assert!(items.iter().filter(|(_, at)| *at < cutoff).all(|(path, _)| delete.contains(path)));
}

#[test]
fn old_backups_survive_while_under_the_maximum() {
    let now = Local::now();
    let items = vec![(PathBuf::from("old.zip"), now - Duration::days(365))];
    let r = Retention {
        keep_all_hours: 4,
        per_day_days: 3,
        per_day: 4,
        daily_days: 7,
    };
    assert!(delete_set(&items, now, &r, 15).is_empty());
}

#[test]
fn dated_world_copies_go_after_a_backup_in_either_layout() {
    let dir = scratch("rolling");
    fs::create_dir_all(dir.join("deeper")).unwrap();
    let names = [
        "TheIsland_WP.ark",
        "TheIsland_WP_08.11.2026_12.00.00.ark",
        "TheIsland_WP_2026-11-08_12-00-00.ark",
        "a.arkprofile",
        "deeper/TheIsland_WP_08.11.2026_12.00.00.ark",
    ];
    for name in names {
        fs::write(dir.join(name), b"x").unwrap();
    }
    fs::write(dir.join("Other_WP_08.11.2026_12.00.00.ark"), b"x").unwrap();
    let what = Contents {
        before_update: None,
        save_games: None,
        map: "TheIsland_WP".into(),
        advanced: false,
        profiles: false,
        cluster: None,
        settings: vec![],
        mods: vec![],
        server: None,
    };
    let since = std::time::SystemTime::now();
    let (backup, _) = create(&dir, &dir.join("backups"), false, &what).unwrap();
    let broken = dir.join("backups").join("TheIsland_WP_09.11.2026_12.00.00.zip");
    fs::write(&broken, &fs::read(&backup).unwrap()[..20]).unwrap();
    assert_eq!(
        remove_rolling_copies(&dir, &broken, since, None, None),
        0,
        "a cut-short zip never stands in for the world"
    );
    assert_eq!(remove_rolling_copies(&dir, &dir.join("missing.zip"), since, None, None), 0);
    let before = since - std::time::Duration::from_secs(3600);
    assert_eq!(
        remove_rolling_copies(&dir, &backup, before, None, None),
        0,
        "copies written after the backup began stay"
    );
    assert_eq!(remove_rolling_copies(&dir, &backup, since, None, None), 2);
    assert!(
        dir.join("TheIsland_WP.ark").exists()
            && dir.join("a.arkprofile").exists()
            && dir.join("deeper/TheIsland_WP_08.11.2026_12.00.00.ark").exists()
    );
    assert!(
        dir.join("Other_WP_08.11.2026_12.00.00.ark").exists(),
        "another world's copies aren't in this backup"
    );
    assert!(
        stamp_of(Path::new("TheIsland_WP_2026-11-08_12-00-00.zip")).is_some(),
        "ISO-style world copies are also recognized"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn the_backup_just_made_survives_pruning_after_the_clock_goes_back() {
    let dir = scratch("prune-made");
    // An hour after the clocks go back, the new backup's name reads as older than the last one.
    let (older, made) = (dir.join("Map_25.10.2026_02.45.00.zip"), dir.join("Map_25.10.2026_02.15.00.zip"));
    real_zip(&older);
    real_zip(&made);
    assert_eq!(prune_simple(&dir, "Map", 1, &made).unwrap(), 1);
    assert!(made.exists() && !older.exists());
    real_zip(&older);
    let none = Retention {
        keep_all_hours: 0,
        per_day_days: 0,
        per_day: 0,
        daily_days: 0,
    };
    prune_tiered(&dir, "Map", &none, 60, &made).unwrap();
    assert!(made.exists());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_newest_backup_survives_an_empty_or_huge_policy() {
    let now = Local::now();
    let items: Vec<_> = (1..5)
        .map(|d| (PathBuf::from(format!("{d}.zip")), now - Duration::days(d)))
        .collect();
    let none = Retention {
        keep_all_hours: 0,
        per_day_days: 0,
        per_day: 0,
        daily_days: 0,
    };
    let delete = delete_set(&items, now, &none, 60);
    assert!(!delete.contains(&PathBuf::from("1.zip")) && delete.len() == 3);
    let huge = Retention {
        keep_all_hours: i64::MAX,
        per_day_days: i64::MAX,
        per_day: 4,
        daily_days: i64::MAX,
    };
    assert!(
        delete_set(&items, now, &huge, 60).is_empty(),
        "no overflow panic, and everything is kept"
    );
}

#[test]
fn slots_partition_the_whole_day_even_for_uneven_divisions() {
    let at = Local.with_ymd_and_hms(2026, 11, 4, 23, 59, 0).unwrap();
    assert_eq!(slot(at, 7), 6);
    assert_eq!(slot(at, u32::MAX), 1439);
    assert_eq!(slot(at, 0), 0);
    let midday = Local.with_ymd_and_hms(2026, 11, 4, 12, 0, 0).unwrap();
    assert_eq!(slot(midday - Duration::seconds(1), 6), 2);
    assert_eq!(slot(midday, 6), 3);
}

#[test]
fn tier_boundaries_and_spare_capacity_protect_the_newest_history() {
    let now = Local.with_ymd_and_hms(2026, 7, 15, 15, 0, 0).unwrap();
    let policy = Retention {
        keep_all_hours: 1,
        per_day_days: 1,
        per_day: 2,
        daily_days: 1,
    };
    let mut items: Vec<_> = [60, 61, 62, 1500, 1501, 1502, 2940, 3000, 3100]
        .into_iter()
        .map(|minutes| (PathBuf::from(format!("{minutes}.zip")), now - Duration::minutes(minutes)))
        .collect();
    // One recent, two sampled, two daily. The tiers occupy five of six
    // budgeted places. The newest archive older than all tiers keeps the sixth.
    assert_eq!(policy_maximum(&policy, 20), 6);
    assert_eq!(
        delete_set(&items, now, &policy, 20),
        HashSet::from([PathBuf::from("62.zip"), PathBuf::from("1502.zip"), PathBuf::from("3100.zip")])
    );
    items.swap(0, 1);
    assert!(delete_set(&items, now, &policy, 20).is_empty());
}

#[test]
fn simple_mode_takes_only_the_world_and_skips_rolling_copies() {
    let dir = scratch("pick");
    for name in ["Map.ark", "Map_04.11.2026_10.15.00.ark", "a.arkprofile", "b.arkrbf", "c.tmp"] {
        fs::write(dir.join(name), b"x").unwrap();
    }
    let mut what = Contents {
        before_update: None,
        save_games: None,
        map: "Map".into(),
        advanced: false,
        profiles: true,
        cluster: None,
        settings: vec![],
        mods: vec![],
        server: None,
    };
    assert_eq!(pick_files(&dir, &what, false, None, &mut Vec::new()).unwrap().len(), 1);
    what.advanced = true;
    assert_eq!(pick_files(&dir, &what, false, None, &mut Vec::new()).unwrap().len(), 2);
    what.profiles = false;
    assert_eq!(pick_files(&dir, &what, false, None, &mut Vec::new()).unwrap().len(), 1);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn create_prune_and_restore_round_trip() {
    let dir = scratch("backup");
    let world = dir.join("Map.ark");
    let write_world = |bytes: &[u8], seconds| {
        fs::write(&world, bytes).unwrap();
        File::options()
            .write(true)
            .open(&world)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + StdDuration::new(seconds, 123_456_789))
            .unwrap();
        fs::metadata(&world).unwrap().modified().unwrap()
    };
    let backed_up_at = write_world(b"world", 1_700_000_001);
    let ini = std::env::temp_dir().join(format!("hub-backup-ini-{}.ini", std::process::id()));
    fs::write(&ini, b"[A]").unwrap();
    let what = Contents {
        before_update: None,
        save_games: None,
        map: "Map".into(),
        advanced: true,
        profiles: true,
        cluster: None,
        settings: vec![("Game.ini", ini.clone())],
        mods: vec![7],
        server: None,
    };
    let (backup, failed) = create(&dir, &dir, true, &what).unwrap();
    assert!(failed.is_empty());
    fs::remove_file(ini).unwrap();
    let undo_at = write_world(b"changed", 1_700_000_003);
    let targets = Targets {
        map: "Map".into(),
        save_games: dir.join("restored-mods"),
        saves: dir.clone(),
        ini: dir.join("ini"),
        cluster: dir.clone(),
        cluster_id: "abc".into(),
        owner: String::new(),
        others: None,
    };
    assert_eq!(restore(&backup, &targets, &Pick::World).unwrap(), 1);
    assert_eq!(fs::read(dir.join("Map.ark")).unwrap(), b"world");
    assert_eq!(fs::metadata(&world).unwrap().modified().unwrap(), backed_up_at);
    assert!(!dir.join("ini").exists(), "settings stay out of a world restore");
    assert!(can_undo(&targets));
    undo_restore(&targets).unwrap();
    assert_eq!(fs::read(dir.join("Map.ark")).unwrap(), b"changed");
    assert_eq!(fs::metadata(&world).unwrap().modified().unwrap(), undo_at);
    assert!(!can_undo(&targets));
    assert_eq!(restore(&backup, &targets, &Pick::Settings).unwrap(), 1);
    assert_eq!(fs::read(dir.join("ini").join("Game.ini")).unwrap(), b"[A]");
    assert!(entries(&backup).unwrap().contains(&"Map.mods".to_string()));
    let other = dir.join("elsewhere");
    assert_eq!(move_all(&dir, &other).unwrap(), 1);
    assert_eq!(list(&other).len(), 1);
    fs::remove_file(dir.join("last-restore-undo.zip")).unwrap();
    assert_eq!(prune_simple(&dir, "Map", 0, &backup).unwrap(), 0, "manual backups must survive");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn settings_archive_names_round_trip_and_the_oldest_are_pruned() {
    let at = Local.with_ymd_and_hms(2026, 3, 4, 5, 6, 7).unwrap();
    assert_eq!(settings_name(at), "ConfigBackup_2026-03-04_05-06-07.zip");
    assert_eq!(stamp_of(Path::new(&settings_name(at))), Some(at));
    let dir = scratch("settings-backup");
    for day in 1..=4 {
        fs::write(
            dir.join(settings_name(Local.with_ymd_and_hms(2026, 3, day, 0, 0, 0).unwrap())),
            b"x",
        )
        .unwrap();
    }
    fs::write(dir.join("Map_01.01.2020_00.00.00.zip"), b"x").unwrap();
    assert_eq!(prune_settings(&dir, 2), 2);
    assert!(dir.join("ConfigBackup_2026-03-04_00-00-00.zip").exists());
    assert!(dir.join("ConfigBackup_2026-03-03_00-00-00.zip").exists());
    assert!(!dir.join("ConfigBackup_2026-03-02_00-00-00.zip").exists());
    assert!(dir.join("Map_01.01.2020_00.00.00.zip").exists(), "only settings backups are pruned");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cached_bak26_every_name_is_told_dated_as_reading_each_part_of_it_would() {
    let all = |name: &str| {
        let chars: Vec<char> = name.chars().collect();
        chars
            .windows(STAMP_LEN)
            .any(|w| parse_stamp(&w.iter().collect::<String>()).is_some())
    };
    let names = [
        "TheIsland_WP_01.02.2024_10.11.12",
        "TheIsland_WP 1.02.2024_10.11.12",
        "TheIsland_WP",
        "2024-02-01_10-11-12",
        "x+2024-2-01_10-11-12",
        "x -024-02-01_10-11-12",
        "01.02.2024_10.11.12AntiCorruptionBackup",
        "001.02.2024_10.11.12",
        "TheIsland_WP_99.02.2024_10.11.12",
        "ünïcode_01.02.2024_10.11.12_é",
        "\u{2003}1.02.2024_10.11.12",
        "\t1.02.2024_10.11.12",
        "0001020304050607080910",
        "-1.02.2024_10.11.12",
        "+1.02.2024_10.11.12",
        "",
        "1",
    ];
    for name in names {
        assert_eq!(has_stamp(Path::new(&format!("{name}.ark"))), all(name), "{name:?}");
    }
    assert!(all(names[0]) && all(names[1]) && all(names[3]) && !all(names[2]));
}

#[test]
fn portable_backups_filter_duplicates_and_restore_local_credentials() {
    let dir = scratch("portable-ini");
    let saves = dir.join("saves");
    fs::create_dir_all(&saves).unwrap();
    fs::write(saves.join("Map.ark"), b"world").unwrap();
    let settings = dir.join("GameUserSettings.ini");
    let game = dir.join("Game.ini");
    let raw = "[ServerSettings]\r\nServerPassword=marker-one\r\nRate=3\r\n[ServerSettings]\r\n SERVERadminPASSWORD = marker-two\r\nserverpassword=marker-three\r\n";
    fs::write(&settings, raw).unwrap();
    fs::write(&game, "[Other]\nSpectatorPassword=marker-four\n").unwrap();
    let mut what = only_world("Map");
    what.settings = vec![("Game.ini", game), ("GameUserSettings.ini", settings.clone())];
    let out = dir.join("out");
    let (world, failed) = create(&saves, &out, false, &what).unwrap();
    assert!(failed.is_empty(), "{failed:?}");
    let setup = create_settings(&what.settings, &out, 5).unwrap().unwrap();
    for path in [&world, &setup] {
        let mut zip = open_zip(path).unwrap();
        for i in 0..zip.len() {
            let mut bytes = Vec::new();
            zip.by_index(i).unwrap().read_to_end(&mut bytes).unwrap();
            assert!(!String::from_utf8_lossy(&bytes).contains("marker-"));
        }
    }
    assert_eq!(fs::read_to_string(&settings).unwrap(), raw);
    let legacy = dir.join("legacy.zip");
    zip_of(&legacy, [("GameUserSettings.ini", raw.as_bytes())], None, zip_options());
    for path in [&world, &setup, &legacy] {
        fs::write(
            &settings,
            "[ServerSettings]\nServerAdminPassword=local-admin\nServerPassword=local-join\n",
        )
        .unwrap();
        restore_settings(path, &dir, &out, 10).unwrap();
        let restored = fs::read_to_string(&settings).unwrap();
        assert!(!restored.contains("marker-"));
        for (key, value) in [
            ("ServerAdminPassword", "local-admin"),
            ("ServerPassword", "local-join"),
            ("Rate", "3"),
        ] {
            assert_eq!(crate::ini::get(&restored, "ServerSettings", key).as_deref(), Some(value));
        }
    }
    for bom in [[0xff, 0xfe], [0xfe, 0xff]] {
        let encoded = crate::ini::encode_like(&bom, raw);
        let clean = portable_ini(&encoded, None).unwrap();
        assert!(clean.starts_with(&bom));
        assert!(!crate::ini::decode_ansi(&clean).unwrap().contains("marker-"));
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn portable_settings_exclude_private_links_and_tokens() {
    let raw = b"[X]\nAdminListURL=https://example.org/opaque\n;AdminListURL=https://example.org/other\nDiscordWebhook=private\nBotToken=private\nUrl=https://user:pass@example.org\nRate=2\n";
    assert_eq!(portable_ini(raw, None).unwrap(), b"[X]\nRate=2\n");
}

#[test]
fn missing_mod_folder_is_optional_but_io_errors_mark_the_world_incomplete() {
    let dir = scratch("mod-omissions");
    let saves = dir.join("saves");
    let out = dir.join("out");
    fs::create_dir_all(&saves).unwrap();
    fs::write(saves.join("Map.ark"), b"world").unwrap();
    let mods = dir.join("SaveGames");
    let ini = dir.join("Game.ini");
    let mut what = only_world("Map");
    what.save_games = Some(mods.clone());
    what.settings = vec![("Game.ini", ini.clone())];
    what.server = Some("{}".into());
    fs::create_dir_all(&mods).unwrap();
    fs::write(mods.join("mod.sav"), b"data").unwrap();
    fs::write(&ini, "[A]").unwrap();
    let complete = create_made_owned(&saves, &out, false, &what, false, "me").unwrap();
    assert!(complete.failed.is_empty());
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let locked = File::options().read(true).share_mode(0).open(mods.join("mod.sav")).unwrap();
        let partial = create_made_owned(&saves, &out, false, &what, false, "me").unwrap();
        assert!(partial.failed.iter().any(|e| e.contains("mod.sav")));
        assert!(is_incomplete(&partial.path, "Map") && complete.path.exists());
        drop(locked);
    }
    fs::remove_dir_all(&mods).unwrap();
    fs::remove_file(&ini).unwrap();
    let missing = create_made_owned(&saves, &out, false, &what, false, "me").unwrap();
    assert!(missing.failed.is_empty());
    let mut warnings = Vec::new();
    prune_complete(&out, "Map", &Limit::Newest(1), &missing.path, Some("me"), None, |message| {
        warnings.push(message)
    })
    .unwrap();
    assert!(complete.path.exists() && warnings.iter().any(|w| w.contains("mod saves") && w.contains("Game.ini")));
    fs::write(&mods, b"not a directory").unwrap();
    fs::create_dir(&ini).unwrap();
    what.server = None;
    let broken = create_made_owned(&saves, &out, false, &what, false, "me").unwrap();
    assert!(is_incomplete(&broken.path, "Map"));
    assert!(entries(&broken.path).unwrap().contains(&"Map.ark".into()));
    for label in ["SaveGames", "Game.ini", SETTINGS_FILE] {
        assert!(broken.failed.iter().any(|e| e.contains(label)), "{:?}", broken.failed);
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn settings_backup_holds_both_files_and_is_skipped_when_one_is_missing() {
    let dir = scratch("settings-zip");
    fs::write(dir.join("Game.ini"), b"[A]").unwrap();
    let files = [
        ("Game.ini", dir.join("Game.ini")),
        ("GameUserSettings.ini", dir.join("GameUserSettings.ini")),
    ];
    let out = dir.join("out");
    assert_eq!(create_settings(&files, &out, 3).unwrap(), None);
    assert!(!out.exists(), "nothing is made when a file is missing");
    fs::write(dir.join("GameUserSettings.ini"), b"[B]").unwrap();
    let made = create_settings(&files, &out, 3).unwrap().unwrap();
    assert_eq!(entries(&made).unwrap().len(), 2);
    assert!(fs::read_dir(&out)
        .unwrap()
        .flatten()
        .all(|e| e.path().extension().is_some_and(|x| x == "zip")));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_backup_folder_not_made_yet_has_nothing_to_move_unless_the_folder_above_is_gone_too() {
    let root = scratch("move-not-made");
    let new = root.join("new");
    assert_eq!(move_all(&new, &root.join("to")).unwrap(), 0);
    assert!(check_move_source(&new).is_ok());
    // On Linux an absent mount looks like this. Windows still sees the drive, so it's empty there.
    let gone = root.join("gone").join("Backups");
    assert_eq!(move_all(&gone, &root.join("to2")).is_err(), cfg!(not(windows)));
    assert_eq!(check_move_source(&gone).is_err(), cfg!(not(windows)));
    assert_eq!(root.join("to2").exists(), cfg!(windows), "a refused move makes nothing");
    fs::remove_dir_all(root).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn a_linked_settings_backup_folder_is_never_followed() {
    let root = scratch("linked-config-backups");
    let elsewhere = root.join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    let theirs = elsewhere.join(settings_name(Local::now() - Duration::days(3)));
    fs::write(&theirs, b"not ours").unwrap();
    let folder = root.join(SETTINGS_FOLDER);
    std::os::unix::fs::symlink(&elsewhere, &folder).unwrap();
    let ini = root.join("Game.ini");
    fs::write(&ini, b"[S]\nServerAdminPassword=secret\n").unwrap();
    assert!(create_settings(&[("Game.ini", ini.clone())], &folder, 1).is_err());
    assert_eq!(prune_settings(&folder, 0), 0);
    assert!(list_settings(&folder).is_empty());
    assert!(delete_backup_file(&folder, &folder.join(theirs.file_name().unwrap())).is_err());
    let names: Vec<_> = fs::read_dir(&elsewhere).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names, [theirs.file_name().unwrap()], "nothing written or pruned through the link");

    fs::remove_file(&folder).unwrap();
    let made = create_settings(&[("Game.ini", ini)], &folder, 1).unwrap().unwrap();
    assert_eq!(list_settings(&folder), [(made.clone(), stamp_of(&made).unwrap())]);
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(fs::metadata(&made).unwrap().permissions().mode() & 0o777, 0o600);
    fs::remove_dir_all(root).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn a_save_is_removed_only_while_it_matches_and_nobody_has_it_open() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    let root = scratch("remove-unchanged");
    let save = root.join("Map.ark");
    fs::write(&save, b"world").unwrap();
    let crc = crc32fast::hash(b"world");
    assert!(!remove_if_unchanged(&save, 5, crc ^ 1).unwrap());
    assert!(!remove_if_unchanged(&save, 4, crc).unwrap());
    let link = root.join("Link.ark");
    std::os::unix::fs::symlink("Map.ark", &link).unwrap();
    assert!(!remove_if_unchanged(&link, 5, crc).unwrap(), "a link is never followed");
    assert!(fs::symlink_metadata(&link).is_ok());
    let twin = root.join("Twin.ark");
    fs::hard_link(&save, &twin).unwrap();
    assert!(!remove_if_unchanged(&save, 5, crc).unwrap(), "a hard-linked save stays");
    fs::remove_file(&twin).unwrap();

    let mut reader = Command::new("sh")
        .args(["-ec", r#"exec 3<"$1"; printf 'ready\n'; read -r _"#, "hold-save"])
        .arg(&save)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(reader.stdout.as_mut().unwrap()).read_line(&mut line).unwrap();
    let error = remove_if_unchanged(&save, 5, crc).unwrap_err();
    let _ = reader.kill();
    let _ = reader.wait();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(fs::read(&save).unwrap(), b"world");

    // A fork elsewhere in the test process may hold a copy of the descriptor for a moment.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match remove_if_unchanged(&save, 5, crc) {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock && std::time::Instant::now() < deadline => {
                thread::sleep(StdDuration::from_millis(10))
            }
            result => break assert!(result.unwrap()),
        }
    }
    assert!(!save.exists());
    assert!(remove_if_unchanged(&save, 5, crc).unwrap(), "one already gone counts as deleted");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_upload_safety_copy_keeps_each_settings_files_time() {
    let root = scratch("upload-copy-time");
    let dir = root.join("ini");
    fs::create_dir_all(&dir).unwrap();
    let ini = dir.join("Game.ini");
    fs::write(&ini, b"[x]").unwrap();
    let then = SystemTime::UNIX_EPOCH + StdDuration::from_secs(1_600_000_000);
    File::options().write(true).open(&ini).unwrap().set_modified(then).unwrap();
    let zip = create_upload_copy(&[("Game.ini", b"[x]".to_vec())], &dir, &root.join("kept"))
        .unwrap()
        .unwrap();
    let mut archive = zip::ZipArchive::new(File::open(&zip).unwrap()).unwrap();
    assert_eq!(entry_modified(&archive.by_name("Game.ini").unwrap()), Some(then));
    fs::remove_dir_all(root).unwrap();
}
