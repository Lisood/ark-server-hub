use super::*;
use crate::config::{SeenWorld, WorldMark};
use crate::paths::TestDir;

const BIG: usize = 4 << 20;
const SMALL: usize = 1 << 20;

fn at(hours: i64) -> DateTime<Local> {
    Local::now() - Duration::hours(hours)
}

/// An automatic backup of `Map` made `hours` ago by "me", holding a world of `size` bytes.
fn aged(dir: &Path, mark: &str, hours: i64, size: usize) -> PathBuf {
    let path = dir.join(format!("Map_{mark}{}.zip", at(hours).format(STAMP)));
    world_zip(&path, size);
    path
}

fn world_zip(path: &Path, size: usize) {
    let owner = format!("{}me", String::from_utf8_lossy(BACKUP_OWNER));
    zip_of(path, [("Map.ark", vec![0u8; size])], Some(owner), zip_options());
}

fn prune<'a>(dir: &Path, limit: &Limit, made: &Path, known: impl Into<Known<'a>>) -> usize {
    prune_complete(dir, "Map", limit, made, Some("me"), known, |_| {}).unwrap()
}

fn lost(dir: &Path, made: &Path, mark: Option<WorldMark>) -> Option<Shrank> {
    shrank(dir, "Map", "me", made, mark)
}

#[test]
fn nothing_is_pruned_by_part_of_a_folder() {
    let dir = TestDir::new("prune-partly");
    fs::create_dir_all(&dir).unwrap();
    let before: Vec<PathBuf> = (10..14).map(|hours| aged(&dir, "", hours, BIG)).collect();
    let lost = aged(&dir, "", 9, SMALL);
    let made = aged(&dir, "", 1, BIG / 8 * 5);
    assert_eq!(prune(&dir, &Limit::Newest(2), &made, None), 0, "all from before the loss stay");
    // Without the small one the world never shrank by half, and those from before it are only old.
    UNLISTED.set(lost.file_name().map(|name| name.to_string_lossy().into_owned()));
    let pruned = prune_complete(&dir, "Map", &Limit::Newest(2), &made, Some("me"), None, |_| {});
    UNLISTED.take();
    assert!(before.iter().all(|path| path.exists()));
    assert!(pruned.is_err());
}

#[test]
fn neither_incomplete_backups_nor_room_for_a_new_one_are_taken_from_part_of_a_folder() {
    let missing = |path: &Path| UNLISTED.set(path.file_name().map(|name| name.to_string_lossy().into_owned()));
    let grown = BIG / 8 * 5;
    for made in ["", INCOMPLETE] {
        let dir = TestDir::new("limit-partly");
        fs::create_dir_all(&dir).unwrap();
        let before: Vec<PathBuf> = (3..16).map(|hours| aged(&dir, INCOMPLETE, hours, BIG)).collect();
        let lost = aged(&dir, INCOMPLETE, 2, SMALL);
        let limit = |path: &Path| match made {
            "" => prune_incomplete(&dir, "Map", &Limit::Newest(1), path, "me", None),
            _ => limit_incomplete(&dir, "Map", Some(1), path, "me", None).map(|(gone, ..)| gone),
        };
        let made = aged(&dir, made, 1, grown);
        missing(&lost);
        let part = limit(&made);
        UNLISTED.take();
        assert!(before.iter().all(|path| path.exists()) && part.is_err(), "{part:?}");
        limit(&made).unwrap();
        assert!(before.iter().all(|path| path.exists()), "all from before the loss stay");
    }

    let dir = TestDir::new("room-partly");
    let (saves, out, what) = (saves(&dir, BIG), dir.join("out"), only_world("Map"));
    fs::create_dir_all(&out).unwrap();
    let before: Vec<PathBuf> = (10..14).map(|hours| aged(&out, "", hours, BIG)).collect();
    let lost = aged(&out, "", 9, SMALL);
    (1..4).for_each(|hours| drop(aged(&out, "", hours, grown)));
    let plan = room(&saves, &out, &what);
    let error = make_room(&plan, false, || Some(1)).unwrap_err();
    let need = error.get_ref().unwrap().downcast_ref::<NoRoom>().unwrap().need;
    missing(&lost);
    let part = make_room(&plan, true, || Some(need - 1));
    UNLISTED.take();
    assert!(before.iter().all(|path| path.exists()) && part.is_err(), "{part:?}");
}

#[test]
fn a_world_that_shrank_by_more_than_half_keeps_every_backup_from_before_it() {
    let tiers = || {
        Limit::Tiers(
            Retention {
                keep_all_hours: 0,
                per_day_days: 0,
                per_day: 1,
                daily_days: 0,
            },
            60,
        )
    };
    for limit in [Limit::Newest(2), tiers()] {
        let dir = TestDir::new("world-shrank");
        fs::create_dir_all(&dir).unwrap();
        let before: Vec<PathBuf> = (10..16).map(|hours| aged(&dir, "", hours, BIG)).collect();
        let part = aged(&dir, INCOMPLETE, 14, BIG);
        let first = aged(&dir, "", 9, SMALL);
        assert_eq!(prune(&dir, &limit, &first, None), 0);
        let found = counts(&dir, "Map", "me", None);
        assert!(before.iter().all(|path| found.kept_for(path) == Some(KeptFor::BeforeLoss)));
        assert_eq!(
            found.kept_for(&first),
            Some(KeptFor::AfterLoss),
            "it holds the small world, so it is not the one to go back to"
        );
        // Backups of the new world follow the limits, so there is never more than the one extra set.
        for hours in (1..9).rev() {
            let made = aged(&dir, "", hours, SMALL + hours as usize);
            prune(&dir, &limit, &made, None);
            assert_eq!(prune_incomplete(&dir, "Map", &limit, &made, "me", None).unwrap(), 0);
            let found = lost(&dir, &made, None).expect("still not looked at");
            assert_eq!((found.was, found.now, found.trimmed), (BIG as u64, SMALL as u64, false));
        }
        assert!(before.iter().chain([&part, &first]).all(|path| path.exists()));
        let newer = list(&dir).len() - before.len() - 2;
        assert!((1..=2).contains(&newer), "{newer} backups of the new world");
        // Back at its old size, the limits count everything again but the last of the world that was lost.
        let made = aged(&dir, "", 0, BIG);
        assert!(lost(&dir, &made, None).is_none());
        assert!(prune(&dir, &limit, &made, None) >= before.len() - 1);
        assert!(before[0].exists() && first.exists() && made.exists());
        assert!(before[1..].iter().all(|path| !path.exists()));
    }
}

#[test]
fn a_world_lost_before_a_start_is_known_by_its_size_then_whatever_is_backed_up_since() {
    // Hours since the start, whether the wild dinos had just been cleared, the size of the backups since,
    // and what comes of it: how many of the four older ones stay, and whether there is a notice of the last of them only.
    let cases = [
        (20, false, BIG, 4, Some(false)),
        (20, false, SMALL, 4, Some(false)),
        (20, true, BIG, 1, None),
        (20, true, SMALL, 4, Some(false)),
        (24 * 31, false, BIG, 0, None),
        (24 * 31, false, SMALL, 1, Some(true)),
    ];
    for (hours, dinos, size, stay, notice) in cases {
        let what = format!("{hours} hours, {dinos}, {size}");
        let dir = TestDir::new("lost-at-start");
        fs::create_dir_all(&dir).unwrap();
        let before: Vec<PathBuf> = (1..5).map(|n| aged(&dir, "", hours + n, BIG)).collect();
        let mut seen = Vec::new();
        for size in [SMALL as u64, 0] {
            // The first may be compared already, and a crash and a restart follow it.
            seen = look(&dir, &dir, "Map", "me", None, Known { mark: None, seen: &seen }).unwrap().seen;
            let at = at(hours).timestamp();
            note_seen(
                &mut seen,
                SeenWorld {
                    at,
                    size,
                    dinos,
                    ..Default::default()
                },
            );
        }
        let since: Vec<PathBuf> = (1..5).map(|n| aged(&dir, "", hours - n, size)).collect();
        let found = look(&dir, &dir, "Map", "me", Some(&since[3]), Known { mark: None, seen: &seen }).unwrap();
        assert_eq!(found.shrank.as_ref().map(|shrank| shrank.trimmed), notice, "{what}");
        if let Some(shrank) = found.shrank {
            assert_eq!(
                (shrank.was, shrank.now, shrank.at_start),
                (BIG as u64, SMALL as u64, true),
                "{what}"
            );
        }
        let known = Known {
            mark: None,
            seen: &found.seen,
        };
        prune(&dir, &Limit::Newest(2), &since[3], known);
        assert_eq!(before.iter().filter(|path| path.exists()).count(), stay, "{what}");
        assert!(before[0].exists() || stay == 0, "{what}");
        assert!(since[2].exists() && since[3].exists() && !since[1].exists(), "{what}");
        assert_eq!(
            counts(&dir, "Map", "me", known).held.len(),
            stay + usize::from(since[0].exists()),
            "{what}"
        );
    }
}

/// The sizes backed up, newest first, an hour apart; the newest an hour before the start with a world of `SMALL`.
#[test]
fn backups_of_the_very_world_a_start_had_tell_of_the_loss_before_them_and_others_dont() {
    let mark = |hours: i64, size: usize| {
        Some(WorldMark {
            at: at(hours).timestamp() - 1800,
            size: size as u64,
        })
    };
    // With the backup the loss is told from, and the one named as the last from before it.
    type Told = Option<(usize, usize)>;
    let cases: [(&[usize], Option<WorldMark>, Told); 7] = [
        (&[SMALL, BIG, BIG], None, Some((0, 1))),
        (&[SMALL, SMALL, BIG], None, Some((1, 2))),
        (&[SMALL, SMALL], None, None),
        // The server ran in between, so the backups themselves tell of it.
        (&[SMALL + 1, BIG], None, None),
        (&[SMALL, SMALL * 2, BIG], None, None),
        // Its owner chose that small world, or an even bigger one since.
        (&[SMALL, SMALL, BIG], mark(2, SMALL), None),
        (&[SMALL, SMALL * 2, BIG], mark(2, BIG), Some((0, 1))),
    ];
    for (n, (sizes, mark, told)) in cases.into_iter().enumerate() {
        let dir = TestDir::new("same-world");
        fs::create_dir_all(&dir).unwrap();
        let made: Vec<PathBuf> = (2..).zip(sizes).map(|(hours, size)| aged(&dir, "", hours, *size)).collect();
        let seen = [SeenWorld {
            at: at(1).timestamp(),
            size: SMALL as u64,
            ..Default::default()
        }];
        let found = look(&dir, &dir, "Map", "me", None, Known { mark, seen: &seen }).unwrap().seen;
        let expected = told.map(|(first, last)| SeenWorld {
            at: stamp_of(&made[first]).unwrap().timestamp(),
            size: SMALL as u64,
            was: BIG as u64,
            after: made[last].file_name().unwrap().to_string_lossy().into_owned(),
            dinos: false,
        });
        assert_eq!(found, Vec::from_iter(expected), "case {n}");
    }
}

#[test]
fn a_world_back_at_three_quarters_ends_the_notice_but_not_the_hold_on_its_last_backup() {
    let dir = TestDir::new("world-back");
    fs::create_dir_all(&dir).unwrap();
    let limit = Limit::Newest(1);
    let old: Vec<PathBuf> = (20..24).map(|hours| aged(&dir, "", hours, BIG)).collect();
    let first = aged(&dir, "", 15, SMALL);
    let nearly = aged(&dir, "", 14, BIG / 4 * 3 - 1);
    assert!(lost(&dir, &nearly, None).is_some());
    assert_eq!(prune(&dir, &limit, &nearly, None), 0);
    let back = aged(&dir, "", 13, BIG / 4 * 3);
    assert!(lost(&dir, &back, None).is_none());
    assert_eq!(prune(&dir, &limit, &back, None), 1 + old.len() - 1);
    for hours in 8..13 {
        prune(&dir, &limit, &aged(&dir, "", 20 - hours, BIG), None);
    }
    assert!(
        old[0].exists() && first.exists() && list(&dir).len() == 3,
        "it may be another world by now"
    );
    // Lost again: each loss has its own last backup.
    let second = list(&dir)[0].0.clone();
    let again = aged(&dir, "", 5, SMALL);
    prune(&dir, &limit, &again, None);
    let made = aged(&dir, "", 4, BIG);
    prune(&dir, &limit, &made, None);
    assert!([&old[0], &first, &second, &again, &made].iter().all(|path| path.exists()));
    assert_eq!(list(&dir).len(), 5);
    // An answer settles them all.
    let chosen = WorldMark {
        at: at(3).timestamp(),
        size: BIG as u64,
    };
    assert_eq!(prune(&dir, &limit, &aged(&dir, "", 2, BIG), Some(chosen)), 5);
}

#[test]
fn a_world_back_for_a_month_keeps_nothing_from_before_it_was_lost() {
    let dir = TestDir::new("world-back-month");
    fs::create_dir_all(&dir).unwrap();
    aged(&dir, "", 40 * 24, BIG);
    aged(&dir, "", 31 * 24, SMALL);
    aged(&dir, "", 30 * 24, BIG);
    let made = aged(&dir, "", 1, BIG);
    assert_eq!(prune(&dir, &Limit::Newest(1), &made, None), 3);
}

#[test]
fn a_mark_from_a_clock_that_ran_ahead_counts_for_nothing() {
    let mark = |minutes: i64| {
        Some(WorldMark {
            at: (Local::now() + Duration::minutes(minutes)).timestamp(),
            size: 5,
        })
    };
    assert!(known_mark(mark(-5)).is_some() && known_mark(mark(0)).is_some());
    assert!(known_mark(mark(5)).is_none() && known_mark(None).is_none());
}

#[test]
fn incomplete_backups_from_before_a_world_shrank_stay_however_many_there_are() {
    let dir = TestDir::new("world-incomplete");
    fs::create_dir_all(&dir).unwrap();
    (2..14).for_each(|hours| drop(aged(&dir, INCOMPLETE, hours, BIG)));
    let made = aged(&dir, INCOMPLETE, 1, SMALL);
    let limit = |mark: Option<WorldMark>| limit_incomplete(&dir, "Map", Some(1), &made, "me", mark).unwrap().0;
    assert_eq!(limit(None), 0);
    let chosen = WorldMark {
        at: Local::now().timestamp(),
        size: SMALL as u64,
    };
    assert_eq!(limit(Some(chosen)), 3, "the newest ten stay, as ever");
}

#[test]
fn a_loss_is_found_again_when_the_app_opens_even_if_only_a_backup_by_hand_shows_it() {
    let dir = TestDir::new("world-reopened");
    fs::create_dir_all(&dir).unwrap();
    aged(&dir, "", 9, BIG);
    let manual = dir.join(format!("Map_{}_Manual.zip", at(5).format(STAMP)));
    world_zip(&manual, SMALL);
    let told = lost(&dir, &manual, None).unwrap();
    // One dated ahead isn't the newest.
    aged(&dir, "", -5, BIG);
    assert_eq!(shrank_last(&dir, "Map", "me", None), Some(told.clone()));
    let next = aged(&dir, "", 1, SMALL);
    assert_eq!(lost(&dir, &next, None).unwrap().was, told.was);
    // The one by hand is of the small world.
    assert!(by_hand_before(&dir, "Map", "me", &told).is_none());
    world_zip(&dir.join(format!("Map_{}_Manual.zip", at(6).format(STAMP))), BIG);
    assert!(by_hand_before(&dir, "Map", "me", &told).is_some());
    assert!(by_hand_before(&dir, "Map", "another", &told).is_none());
}

#[test]
fn a_smaller_world_its_owner_chose_is_no_loss_but_losing_that_one_is() {
    let dir = TestDir::new("world-chosen");
    fs::create_dir_all(&dir).unwrap();
    let old = aged(&dir, "", 20, BIG);
    let made = aged(&dir, "", 8, SMALL);
    let mark = |hours: i64, size: usize| {
        Some(WorldMark {
            at: at(hours).timestamp(),
            size: size as u64,
        })
    };
    assert!(lost(&dir, &made, None).is_some());
    assert!(lost(&dir, &made, mark(9, 0)).is_none(), "wiped before that backup");
    assert!(
        lost(&dir, &made, mark(7, SMALL)).is_none(),
        "kept, or an old small world restored, after it"
    );
    // Restored at the big size, and the backup after it is small again.
    assert!(lost(&dir, &made, mark(9, BIG)).is_some());
    // A new world that grew after the wipe and was then lost.
    aged(&dir, "", 6, BIG);
    let again = aged(&dir, "", 5, SMALL);
    assert!(lost(&dir, &again, mark(9, 0)).is_some());
    assert_eq!(prune(&dir, &Limit::Newest(1), &again, mark(9, 0)), 0);
    assert_eq!(prune(&dir, &Limit::Newest(1), &again, mark(4, SMALL)), 3);
    assert!(!old.exists() && again.exists());
}

#[test]
fn a_first_backup_a_small_world_and_one_that_cannot_be_measured_are_no_loss() {
    let dir = TestDir::new("world-small");
    fs::create_dir_all(&dir).unwrap();
    let first = aged(&dir, "", 9, SMALL);
    assert!(lost(&dir, &first, None).is_none(), "nothing to compare with");
    let second = aged(&dir, "", 8, SMALL / 3);
    assert!(lost(&dir, &second, None).is_some());
    fs::remove_file(&first).unwrap();
    assert!(lost(&dir, &aged(&dir, "", 7, 10), None).is_none(), "no map's save is this small");
    // Another map's backups are never compared, nor another server's.
    zip_of(
        &dir.join(format!("Other_{}.zip", at(6).format(STAMP))),
        [("Other.ark", vec![0u8; BIG])],
        Some(format!("{}me", String::from_utf8_lossy(BACKUP_OWNER))),
        zip_options(),
    );
    zip_of(
        &dir.join(format!("Map_{}.zip", at(6).format(STAMP))),
        [("Map.ark", vec![0u8; BIG])],
        Some(format!("{}another", String::from_utf8_lossy(BACKUP_OWNER))),
        zip_options(),
    );
    assert!(lost(&dir, &aged(&dir, "", 5, SMALL / 3), None).is_none());
}

#[test]
fn a_backup_made_by_hand_after_the_loss_counts_and_a_half_size_world_does_not() {
    let dir = TestDir::new("world-manual");
    fs::create_dir_all(&dir).unwrap();
    let old: Vec<PathBuf> = (5..9).map(|hours| aged(&dir, "", hours, BIG)).collect();
    let manual = dir.join(format!("Map_{}_Manual.zip", at(1).format(STAMP)));
    world_zip(&manual, SMALL);
    assert_eq!(prune(&dir, &Limit::Newest(1), &manual, None), 0);
    fs::remove_file(&manual).unwrap();
    let made = aged(&dir, "", 1, BIG / 2 + 1);
    assert!(lost(&dir, &made, None).is_none());
    assert_eq!(prune(&dir, &Limit::Newest(1), &made, None), old.len());
}

#[test]
fn a_loss_only_a_backup_by_hand_shows_keeps_the_last_copy_too() {
    let dir = TestDir::new("world-manual-only");
    fs::create_dir_all(&dir).unwrap();
    let limit = Limit::Newest(1);
    let old: Vec<PathBuf> = (20..24).map(|hours| aged(&dir, "", hours, BIG)).collect();
    let manual = dir.join(format!("Map_{}_Manual.zip", at(15).format(STAMP)));
    world_zip(&manual, SMALL);
    // Over half the old size again before the next automatic one.
    let made = aged(&dir, "", 10, BIG / 2 + 1);
    assert_eq!(lost(&dir, &made, None).unwrap().was, BIG as u64);
    assert_eq!(prune(&dir, &limit, &made, None), 0);
    let counts = counts(&dir, "Map", "me", None);
    assert_eq!((counts.counted, counts.unmanaged), (1, 0), "one by hand is in neither");
    let back = aged(&dir, "", 5, BIG);
    assert!(lost(&dir, &back, None).is_none());
    assert_eq!(prune(&dir, &limit, &back, None), old.len());
    assert!([&old[0], &manual, &back].iter().all(|path| path.exists()));
    assert_eq!(list(&dir).len(), 3);
}

#[test]
fn a_loss_nobody_looks_at_keeps_only_the_last_backup_from_before_it_after_a_month() {
    let dir = TestDir::new("world-month");
    fs::create_dir_all(&dir).unwrap();
    let days = |days: i64| days * 24;
    let old: Vec<PathBuf> = (40..45).map(|day| aged(&dir, "", days(day), BIG)).collect();
    let part = aged(&dir, INCOMPLETE, days(39), BIG);
    let first = aged(&dir, "", days(31), SMALL);
    let made = aged(&dir, "", 1, SMALL);
    prune_incomplete(&dir, "Map", &Limit::Newest(1), &made, "me", None).unwrap();
    assert_eq!(prune(&dir, &Limit::Newest(1), &made, None), old.len() - 1);
    assert!(old[0].exists() && first.exists() && made.exists() && !part.exists());
    let found = lost(&dir, &made, None).unwrap();
    let size = |path: &Path| fs::metadata(path).unwrap().len();
    assert!(found.trimmed);
    assert_eq!(found.kept, size(&old[0]) + size(&first));
}

fn saves(root: &Path, size: usize) -> PathBuf {
    let saves = root.join("saves");
    fs::create_dir_all(&saves).unwrap();
    fs::write(saves.join("Map.ark"), vec![0u8; size]).unwrap();
    saves
}

#[test]
fn the_last_three_backups_from_before_game_updates_stay_outside_the_limits() {
    let dir = TestDir::new("before-update");
    let (saves, out) = (saves(&dir, 100), dir.join("out"));
    // Each an hour after the one before, as those made in one second take each other's names once some are deleted.
    let hour = std::cell::Cell::new(20);
    let make = |build: Option<&str>| {
        let what = Contents {
            before_update: build.map(str::to_owned),
            ..only_world("Map")
        };
        let new = create_made_owned(&saves, &out, false, &what, false, "me").unwrap().path;
        let made = out.join(format!("Map_{}.zip", at(hour.replace(hour.get() - 1)).format(STAMP)));
        fs::rename(new, &made).unwrap();
        prune(&out, &Limit::Newest(2), &made, None);
        made
    };
    let gone = make(Some("1"));
    let two = make(Some("2"));
    let failed: Vec<PathBuf> = (0..4).map(|_| make(Some("3"))).collect();
    let unknown = make(Some(""));
    let ordinary: Vec<PathBuf> = (0..4).map(|_| make(None)).collect();
    // An update that kept failing counts once, by its newest.
    assert!(two.exists() && failed[3].exists() && unknown.exists());
    assert!(!gone.exists() && failed[..3].iter().all(|path| !path.exists()));
    assert_eq!(ordinary.iter().filter(|path| path.exists()).count(), 2);
    let counts = counts(&out, "Map", "me", None);
    assert_eq!((counts.counted, counts.unmanaged, counts.before_update.0), (2, 0, 3));
    assert_eq!(
        counts.before_update.1,
        [&two, &failed[3], &unknown]
            .iter()
            .map(|p| fs::metadata(p).unwrap().len())
            .sum::<u64>()
    );
    // Its name says nothing new, so earlier versions list and restore it like any other.
    assert!(own_file(two.file_name().unwrap().to_str().unwrap(), "Map").is_some_and(|(_, zip)| zip));
    assert_eq!(entries(&two).unwrap(), ["Map.ark"]);
}

#[test]
fn the_games_own_dated_copy_of_a_much_larger_world_stays() {
    let dir = TestDir::new("rolling-larger");
    let saves = saves(&dir, SMALL);
    let copy = saves.join("Map_08.11.2026_12.00.00.ark");
    let backup = create(&saves, &dir.join("out"), false, &only_world("Map")).unwrap().0;
    let lost = |at_start: bool| Shrank {
        was: BIG as u64,
        now: SMALL as u64,
        since: Local::now() + Duration::seconds(9),
        kept: 0,
        trimmed: false,
        at_start,
        dinos: false,
    };
    let remove = |size: usize, mark: Option<WorldMark>, shrank: Option<Shrank>| {
        fs::write(&copy, vec![0u8; size]).unwrap();
        let since = SystemTime::now() + StdDuration::from_secs(5);
        remove_rolling_copies(&saves, &backup, since, mark, shrank.as_ref())
    };
    assert_eq!(remove(SMALL * 2 + 1, None, None), 0);
    assert_eq!(remove(SMALL * 2, None, None), 1);
    assert_eq!(
        remove(SMALL * 3 / 2, None, Some(lost(false))),
        0,
        "the world is still smaller than it was"
    );
    assert_eq!(remove(SMALL, None, Some(lost(false))), 1);
    assert_eq!(
        remove(SMALL, None, Some(lost(true))),
        0,
        "from before the server started with another world"
    );
    let chosen = WorldMark {
        at: Local::now().timestamp() + 5,
        size: 0,
    };
    assert_eq!(remove(BIG, Some(chosen), None), 1, "its owner has chosen the new world since");
}

fn room<'a>(saves: &'a Path, folder: &'a Path, what: &'a Contents) -> Plan<'a> {
    Plan {
        saves,
        folder,
        what,
        everything: false,
        owner: "me",
        mark: None,
        seen: &[],
    }
}

fn stored(dir: &Path) -> u64 {
    list_sized(dir).iter().map(|(_, _, size)| size).sum()
}

/// As `aged`, taking its whole size on the drive too.
fn heavy(dir: &Path, hours: i64, build: Option<&str>) -> PathBuf {
    let path = dir.join(format!("Map_{}.zip", at(hours).format(STAMP)));
    let options = zip_options().compression_method(CompressionMethod::Stored).compression_level(None);
    let owner = format!("{}me", String::from_utf8_lossy(BACKUP_OWNER));
    let mut zip = ZipWriter::new(File::create(&path).unwrap());
    zip.set_comment(owner).unwrap();
    let noted: FullFileOptions = zip::write::FileOptions::default().compression_method(CompressionMethod::Stored);
    match build {
        Some(build) => zip
            .start_file("Map.ark", noted.with_file_comment(keeping::before_update_note(build)))
            .unwrap(),
        None => zip.start_file("Map.ark", options).unwrap(),
    }
    zip.write_all(&vec![1u8; BIG]).unwrap();
    zip.finish().unwrap();
    path
}

#[test]
fn a_drive_without_room_loses_its_oldest_automatic_backups_first_and_only_when_that_helps() {
    let dir = TestDir::new("room");
    let (saves, out, what) = (saves(&dir, BIG), dir.join("out"), only_world("Map"));
    fs::create_dir_all(&out).unwrap();
    let mut all: Vec<PathBuf> = (1..=8).map(|hours| heavy(&out, hours, (hours == 8).then_some("1"))).collect();
    let manual = out.join(format!("Map_{}_Manual.zip", at(30).format(STAMP)));
    fs::copy(&all[0], &manual).unwrap();
    let plan = room(&saves, &out, &what);
    let full = stored(&out);
    // The drive's free space: what is short of the need, and what deleting gives back.
    let free = |start: u64| {
        let out = out.clone();
        move || Some(start + full.saturating_sub(stored(&out)))
    };
    let need = {
        let error = make_room(&plan, false, || Some(1)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        error.get_ref().unwrap().downcast_ref::<NoRoom>().unwrap().need
    };
    assert_eq!(stored(&out), full, "nothing may be deleted here");
    assert!(need > 2 * BIG as u64, "the copy and the archive: {need}");

    // Far too little: deleting all it may would still not be enough, so nothing goes.
    assert!(make_room(&plan, true, free(1)).is_err());
    assert_eq!(stored(&out), full);
    // Two will do.
    assert_eq!(make_room(&plan, true, free(need - BIG as u64 - 1000)).unwrap(), 2);
    let update = all.pop().unwrap();
    assert!(
        update.exists() && manual.exists(),
        "one from before an update and one made by hand stay"
    );
    assert!(!all[6].exists() && !all[5].exists() && all[..5].iter().all(|path| path.exists()));
    // Enough room, or nothing known of it.
    for free in [Some(need), Some(0), None] {
        assert_eq!(make_room(&plan, true, || free).unwrap(), 0);
    }
}

#[test]
fn the_newest_three_stay_and_a_drive_that_gives_nothing_back_is_left_alone() {
    let dir = TestDir::new("room-no-gain");
    let (saves, out, what) = (saves(&dir, BIG), dir.join("out"), only_world("Map"));
    fs::create_dir_all(&out).unwrap();
    let all: Vec<PathBuf> = (1..=5).map(|hours| heavy(&out, hours, None)).collect();
    let plan = room(&saves, &out, &what);
    let error = make_room(&plan, false, || Some(1)).unwrap_err();
    let need = error.get_ref().unwrap().downcast_ref::<NoRoom>().unwrap().need;
    // As a network drive with a recycle bin: what is deleted still takes its space.
    assert!(make_room(&plan, true, || Some(need - 1000)).is_err());
    assert_eq!(all.iter().filter(|path| path.exists()).count(), 4, "one was enough to see it");
    assert!(make_room(&plan, true, || Some(need - 1000)).is_err());
    assert_eq!(all.iter().filter(|path| path.exists()).count(), 4, "and it isn't tried again");

    let error = make_room(&plan, true, || Some(need - 3 * BIG as u64)).unwrap_err().to_string();
    assert!(error.contains("free and it needs about"), "{error}");

    // Two may go of five, so three archives short is too much, and two short isn't.
    let out = dir.join("kept");
    fs::create_dir_all(&out).unwrap();
    let all: Vec<PathBuf> = (1..=5).map(|hours| heavy(&out, hours, None)).collect();
    let plan = room(&saves, &out, &what);
    let full = stored(&out);
    let short = |archives: u64| need - archives * (full / 5) + (full - stored(&out));
    assert!(make_room(&plan, true, || Some(short(3))).is_err());
    assert_eq!(stored(&out), full);
    assert_eq!(make_room(&plan, true, || Some(short(2))).unwrap(), 2);
    assert!(all[..3].iter().all(|path| path.exists()));
}

#[test]
fn making_room_leaves_the_last_copy_of_what_newer_backups_no_longer_hold() {
    let dir = TestDir::new("room-only-copy");
    let (saves, out, what) = (saves(&dir, BIG), dir.join("out"), only_world("Map"));
    fs::create_dir_all(&out).unwrap();
    let all: Vec<PathBuf> = (1..=6).map(|hours| heavy(&out, hours, None)).collect();
    for path in &all[4..] {
        let file = File::options().read(true).write(true).open(path).unwrap();
        let mut zip = ZipWriter::new_append(file).unwrap();
        zip.start_file("clusters/a/player", zip_options()).unwrap();
        zip.write_all(b"uploaded").unwrap();
        zip.finish().unwrap();
    }
    let plan = room(&saves, &out, &what);
    let error = make_room(&plan, false, || Some(1)).unwrap_err();
    let need = error.get_ref().unwrap().downcast_ref::<NoRoom>().unwrap().need;
    let full = stored(&out);
    let short = |archives: u64| need - archives * (full / 6) + (full - stored(&out));
    // Three are older than the newest three, but one of them has the only copy of the cluster data.
    assert!(make_room(&plan, true, || Some(short(3))).is_err());
    assert_eq!(stored(&out), full);
    assert_eq!(make_room(&plan, true, || Some(short(2))).unwrap(), 2);
    let left: Vec<bool> = all.iter().map(|path| path.exists()).collect();
    assert_eq!(left, [true, true, true, false, true, false]);
}

/// The same numbers for the same seed.
struct Dice(u64);

impl Dice {
    fn roll(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mixed = (self.0 ^ (self.0 >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        let mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        mixed ^ (mixed >> 31)
    }

    fn within(&mut self, from: u64, to: u64) -> u64 {
        from + self.roll() % (to - from)
    }
}

/// Bytes of world for each byte of a `light_zip`.
const PACKED: u64 = 1 << 14;

/// A backup whose directory says it holds a world of `world` bytes, and nothing more of it.
fn light_zip(path: &Path, world: u64) {
    let options = zip_options().compression_method(CompressionMethod::Stored).compression_level(None);
    let owner = format!("{}me", String::from_utf8_lossy(BACKUP_OWNER));
    zip_of(path, [("Map.ark", vec![1u8; (world / PACKED) as usize])], Some(owner), options);
    let mut bytes = fs::read(path).unwrap();
    let entry = bytes.windows(4).rposition(|there| there == b"PK\x01\x02").unwrap();
    bytes[entry + 24..entry + 28].copy_from_slice(&u32::try_from(world).unwrap().to_le_bytes());
    fs::write(path, bytes).unwrap();
}

/// A world that came back at under half its size, and that nobody has answered for.
#[derive(Debug)]
struct Unanswered {
    was: u64,
    since: DateTime<Local>,
    /// The last automatic backup of it.
    last: PathBuf,
    /// The world has been about as big again since, or a backup dated since says so: one made while the clock ran ahead does.
    back: bool,
    /// Seen as the server started, so its size since is no answer.
    at_start: bool,
}

struct Kept {
    path: PathBuf,
    at: DateTime<Local>,
    world: u64,
    whole: bool,
}

/// One server's backups over `steps` of a clock of its own, through the functions a backup calls, checked after each.
/// Gives how many worlds were lost and how many backups deleted.
fn random_run(seed: u64, steps: usize, start: DateTime<Local>) -> (usize, usize) {
    let dir = TestDir::new(&format!("random-{seed}"));
    let (saves, out, what) = (saves(&dir, 10), dir.join("out"), only_world("Map"));
    fs::create_dir_all(&out).unwrap();
    let mut dice = Dice(seed);
    let limit = match dice.within(0, 3) {
        0 => Limit::Tiers(
            Retention {
                keep_all_hours: dice.within(0, 24) as i64,
                per_day_days: dice.within(0, 3) as i64,
                per_day: 2,
                daily_days: dice.within(0, 5) as i64,
            },
            60,
        ),
        _ => Limit::Newest(dice.within(1, 6) as usize),
    };
    let mut clock = start;
    let mut world = dice.within(5, 100) << 20;
    let mut mark: Option<WorldMark> = None;
    let mut made: Vec<Kept> = Vec::new();
    let mut losses: Vec<Unanswered> = Vec::new();
    let mut seen: Vec<SeenWorld> = Vec::new();
    let (mut worlds, mut deleted) = (0, 0);
    for step in 0..steps {
        let step = format!("seed {seed}, step {step}");
        clock += Duration::seconds(dice.within(3_600, 40_000) as i64);
        let mut answer = None;
        let mut grown = None;
        match dice.within(0, 100) {
            // By whatever the Hub knows nothing of.
            0..6 => world = (world * dice.within(3, 50) / 100).max(100),
            6..8 => {
                answer = Some(0);
                world = dice.within(100, 3 << 20);
            }
            8..11 => {
                if let Some(old) = made.get(dice.within(0, 12) as usize) {
                    world = old.world;
                    answer = Some(world);
                }
            }
            11..13 => answer = Some(world),
            13 => clock += Duration::hours(dice.within(1, 40 * 24) as i64),
            14 => clock -= Duration::hours(dice.within(1, 72) as i64),
            // Lost, and filled again by the game before anything is backed up.
            15..20 => {
                grown = Some(world * dice.within(20, 130) / 100 + 1000);
                world = if dice.within(0, 3) == 0 {
                    0
                } else {
                    world * dice.within(1, 60) / 100
                };
            }
            _ if world < 120 << 20 => world += world * dice.within(0, 25) / 100 + 1000,
            _ => {}
        }
        keeping::CLOCK.set(Some(clock));
        if let Some(size) = answer {
            losses.clear();
            seen.clear();
            mark = Some(WorldMark {
                at: clock.timestamp(),
                size,
            });
        }
        // A loss seen only in backups dated ahead isn't known until their time comes.
        losses.retain(|loss| loss.since <= clock && clock.signed_duration_since(loss.since) <= Duration::days(30));
        mark = known_mark(mark);
        let chosen = |kept: &Kept| mark.filter(|mark| kept.at.timestamp() <= mark.at).map(|mark| mark.size);
        // The newest first, and how big the world was at the last of them.
        let known_of = |made: &[Kept], clock: DateTime<Local>| {
            let mut there: Vec<(DateTime<Local>, u64, bool, PathBuf)> = made
                .iter()
                .filter(|kept| kept.at <= clock && kept.path.exists())
                .map(|kept| (kept.at, chosen(kept).unwrap_or(kept.world), kept.whole, kept.path.clone()))
                .collect();
            there.sort_by_key(|kept| std::cmp::Reverse(kept.0));
            let was = there.first().map_or(mark.map_or(0, |mark| mark.size), |kept| kept.1);
            (there, was)
        };
        if grown.is_some() || dice.within(0, 3) == 0 {
            let (there, was) = known_of(&made, clock);
            note_seen(
                &mut seen,
                SeenWorld {
                    at: clock.timestamp(),
                    size: world,
                    ..Default::default()
                },
            );
            if was >= WORLD_FLOOR && world < was / 2 {
                let last = made.iter().filter(|kept| kept.whole && kept.world >= was / 2);
                let last = last
                    .filter(|kept| there.iter().any(|(.., path)| *path == kept.path))
                    .max_by_key(|kept| kept.at);
                losses.extend(last.map(|kept| Unanswered {
                    was,
                    since: clock,
                    last: kept.path.clone(),
                    back: false,
                    at_start: true,
                }));
                worlds += usize::from(last.is_some());
            }
            // Or the drive doesn't answer before the next backup.
            if dice.within(0, 2) == 0 {
                seen = look(&out, &out, "Map", "me", None, Known { mark, seen: &seen }).unwrap().seen;
            }
            clock += Duration::seconds(dice.within(2, 3_000) as i64);
            keeping::CLOCK.set(Some(clock));
        }
        world = grown.unwrap_or(world);
        if dice.within(0, 5) == 0 {
            seen = serde_json::from_str(&serde_json::to_string(&seen).unwrap()).unwrap();
            let known = Known { mark, seen: &seen };
            let before = counts(&out, "Map", "me", known);
            keeping::forget_facts(&out);
            assert_eq!(counts(&out, "Map", "me", known), before, "the Hub was opened again, {step}");
        }

        let plan = Plan {
            mark,
            seen: &seen,
            ..room(&saves, &out, &what)
        };
        let full = stored(&out);
        let error = make_room(&plan, false, || Some(1)).unwrap_err();
        let need = error.get_ref().unwrap().downcast_ref::<NoRoom>().unwrap().need;
        let short = if dice.within(0, 4) == 0 {
            dice.within(0, full * 5 / 4 + 2)
        } else {
            0
        };
        if make_room(&plan, true, || Some(need - short + (full - stored(&out)))).is_ok() {
            let whole = dice.within(0, 12) > 0;
            let mut named = clock;
            let path = loop {
                let part = if whole { "" } else { INCOMPLETE };
                let path = out.join(format!("Map_{part}{}.zip", named.format(STAMP)));
                if !path.exists() {
                    break path;
                }
                named += Duration::seconds(1);
            };
            light_zip(&path, world);
            let mut there: Vec<&Kept> = made.iter().filter(|kept| kept.at <= clock && kept.path.exists()).collect();
            there.sort_by_key(|kept| std::cmp::Reverse(kept.at));
            let was = match there.first() {
                Some(newest) => chosen(newest).unwrap_or(newest.world),
                None => mark.map_or(0, |mark| mark.size),
            };
            for loss in &mut losses {
                let as_big = |size: u64| size >= loss.was / 4 * 3;
                loss.back |= as_big(world) || there.iter().any(|kept| kept.at > loss.since && as_big(kept.world));
            }
            if was >= WORLD_FLOOR && world < was / 2 {
                worlds += 1;
                let last = there.iter().find(|kept| kept.whole && kept.world >= was / 2);
                losses.extend(last.map(|kept| Unanswered {
                    was,
                    since: named,
                    last: kept.path.clone(),
                    back: false,
                    at_start: false,
                }));
            }
            let found = look(&out, &out, "Map", "me", Some(&path), Known { mark, seen: &seen }).unwrap();
            seen = found.seen;
            if losses.iter().any(|loss| !loss.back || loss.at_start) {
                assert!(found.shrank.is_some(), "nothing is said, {step}: {losses:?}, {seen:?}");
            }
            let known = Known { mark, seen: &seen };
            if whole {
                prune_incomplete(&out, "Map", &limit, &path, "me", known).unwrap();
                prune(&out, &limit, &path, known);
                if let Limit::Newest(most) = limit {
                    let counted = counts(&out, "Map", "me", known).counted;
                    assert!(counted <= most, "{counted} kept with a limit of {most}, {step}");
                }
            } else {
                limit_incomplete(&out, "Map", Some(2), &path, "me", known).unwrap();
            }
            assert!(path.exists(), "{step}");
            made.push(Kept {
                path,
                at: named,
                world,
                whole,
            });
        }
        for loss in &losses {
            assert!(loss.last.exists(), "the last backup of a lost world went, {step}: {loss:?}");
        }
        let there = made.len();
        made.retain(|kept| kept.path.exists());
        deleted += there - made.len();
    }
    keeping::CLOCK.set(None);
    (worlds, deleted)
}

/// Losses, growth, wipes, restores, a clock that jumps, full drives and a Hub opened again, in any order.
#[test]
fn no_run_of_events_deletes_the_last_backup_of_a_lost_world_within_a_month_unanswered() {
    let seeds = [11, 50, 51, 52, 54, 60, 61, 62, 63, 64, 65, 66];
    // The same start for every run, as the limits go by the time of day.
    let start = DateTime::from_timestamp(1_763_926_120, 0).unwrap().with_timezone(&Local);
    // Side by side, as most of the time goes on small files.
    let (lost, deleted) = std::thread::scope(|scope| {
        let runs = seeds.map(|seed| scope.spawn(move || random_run(seed, 150, start)));
        let each = runs.map(|run| run.join().unwrap());
        each.iter().fold((0, 0), |sum, run| (sum.0 + run.0, sum.1 + run.1))
    });
    assert!(lost > 60 && deleted > 1000, "{lost} losses and {deleted} deleted show little");
}
