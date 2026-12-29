use super::*;
use crate::paths::TestDir;
use std::io::{Read, Write};

fn saved() -> Saved {
    let mut s = Saved::default();
    s.settings.remote = "beta-fixtures".into();
    s.secrets.access_key = "EXAMPLE".into();
    s.secrets.secret_key = "secret-example-test-only".into();
    s.secrets.password = "synthetic recovery word list".into();
    s
}

#[test]
fn windows_wrap_and_manual_uploads_still_respect_quiet_hours() {
    let mut s = saved();
    s.settings.start_hour = 23;
    s.settings.end_hour = 5;
    s.settings.quiet_start = 3;
    s.settings.quiet_end = 8;
    s.settings.auto_worlds = true;
    assert!(s.settings.validate(&s.secrets).is_ok());
    s.enqueue(Item::Disaster, true).unwrap();
    for hour in 0..24 {
        assert_eq!(worker::choose(&s, hour, 0).is_ok(), hour == 23 || hour < 3);
    }
    s.enqueue(Item::Test, false).unwrap();
    for hour in 0..24 {
        let next = worker::choose(&s, hour, 0);
        assert_eq!(next.is_ok(), !(3..8).contains(&hour));
        if let Ok(job) = next {
            assert!(job.item == Item::Test);
        }
    }
    s.settings.quiet_start = 22;
    assert!(s.settings.validate(&s.secrets).is_err());
    s.settings.quiet_end = 22;
    assert!(s.settings.window_available());
}

#[test]
fn a_manual_request_promotes_pending_work_and_keeps_its_id() {
    let mut s = saved();
    s.enqueue(Item::Disaster, true).unwrap();
    let original = s.jobs[0].id.clone();
    s.jobs[0].retry_at = 500;
    assert!(worker::choose(&s, 3, 300).is_err());
    s.enqueue(Item::Disaster, false).unwrap();
    assert_eq!(worker::choose(&s, 9, 300).unwrap().id, original);
    assert!(s.enqueue(Item::Disaster, false).is_err());
    assert_eq!(s.jobs.len(), 1);
}

#[test]
fn a_retry_time_from_a_clock_that_ran_ahead_does_not_hold_a_copy_back() {
    let mut s = saved();
    s.enqueue(Item::Disaster, true).unwrap();
    s.jobs[0].retry_at = 10_000 + 3600;
    assert!(worker::choose(&s, 3, 10_000).is_err(), "the longest wait there is");
    s.jobs[0].retry_at = 10_000 + 3601;
    assert!(worker::choose(&s, 3, 10_000).is_ok());
}

fn world_copy(endpoint: &str, name: &str) -> Item {
    Item::World {
        dir: "backups".into(),
        map: "TheIsland_WP".into(),
        endpoint: endpoint.into(),
        path: Path::new("backups").join(name),
    }
}

#[test]
fn only_the_newest_timed_copy_of_a_world_waits_and_none_asked_for_is_dropped() {
    let name = |day: u32| format!("TheIsland_WP_{day:02}.11.2026_12.00.00.zip");
    let manual = "TheIsland_WP_02.11.2026_12.00.00_Manual.zip";
    let mut s = saved();
    s.enqueue(world_copy("a", &name(1)), true).unwrap();
    s.enqueue(world_copy("a", manual), true).unwrap();
    s.enqueue(world_copy("a", &name(3)), false).unwrap();
    s.enqueue(world_copy("b", &name(3)), true).unwrap();
    s.enqueue(world_copy("a", &name(4)), true).unwrap();
    s.enqueue(world_copy("a", &name(5)), true).unwrap();
    let active = s.jobs[0].id.clone();
    let old = s.jobs[4].id.clone();
    (s.jobs[4].attempts, s.jobs[4].retry_at) = (2, 500);
    assert!(s.replace_waiting(&world_copy("a", &name(6)), Some(&active), None));
    let labels = |s: &Saved| s.jobs.iter().map(|job| job.item.label()).collect::<Vec<_>>();
    assert_eq!(labels(&s), [name(1), manual.into(), name(3), name(3), name(6)]);
    // A new copy, under its own name, that is as close to being given up as the one it stands in for.
    assert!(s.jobs[4].id != old && (s.jobs[4].attempts, s.jobs[4].retry_at) == (2, 500) && s.jobs[4].auto);

    // The world shrank on the 7th: the copy from before that is the one worth having.
    let shrank = crate::backup::stamp_of(Path::new(&name(7)));
    assert!(!s.replace_waiting(&world_copy("a", &name(7)), Some(&active), shrank));
    s.enqueue_auto(world_copy("a", &name(7)));
    assert!(s.replace_waiting(&world_copy("a", &name(8)), Some(&active), shrank));
    assert_eq!(labels(&s)[4..], [name(6), name(8)]);
    // One from before it may be dated later, as the clock ran ahead then.
    s.enqueue(world_copy("a", &name(20)), true).unwrap();
    assert!(s.replace_waiting(&world_copy("a", &name(9)), Some(&active), shrank));
    assert_eq!(labels(&s)[4..], [name(6), name(9), name(20)]);
    s.jobs.pop();
    // Another map, or something else than a world, has its own place.
    let other = Item::World {
        dir: "backups".into(),
        map: "Ragnarok_WP".into(),
        endpoint: "a".into(),
        path: "backups/Ragnarok_WP_09.11.2026_12.00.00.zip".into(),
    };
    assert!(!s.replace_waiting(&other, Some(&active), None));
    assert!(!s.replace_waiting(&Item::Hub("config.json".into()), Some(&active), None));
}

#[test]
fn copies_given_up_are_reported_once_a_day_until_one_arrives() {
    const DAY: i64 = 24 * 60 * 60;
    let mut s = saved();
    assert!(s.trouble().is_none() && !s.alert_due(DAY));
    s.settings.auto_worlds = true;
    s.latest_upload = Some("2026-11-02 14:02  worlds/id/first.zip".into());
    s.gave_up(
        &world_copy("a", "first.zip"),
        "S3 denied access. Check the keys, bucket permissions, region and computer clock.",
    );
    s.gave_up(&world_copy("a", "second.zip"), "S3 request failed: a connection was refused.");
    let trouble = s.trouble().unwrap();
    assert_eq!(
        (trouble.reason.as_str(), trouble.servers.len()),
        ("The destination can't be reached", 1)
    );
    assert!(trouble.headline().contains("since Mon 02 Nov 14:02"), "{}", trouble.headline());
    assert!(!trouble.headline().contains(&s.settings.remote));
    assert!(s.alert_due(10 * DAY));
    assert!(!s.alert_due(10 * DAY + 60) && !s.alert_due(11 * DAY - 1));
    // Kept with the queue, so opening the app again is no news. An older version leaves it out.
    let mut again: Saved = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
    assert!(!again.alert_due(11 * DAY - 1) && again.alert_due(11 * DAY));
    assert!(again.alert_due(5 * DAY), "the clock ran ahead when it was last reported");

    s.enqueue(world_copy("b", "third.zip"), true).unwrap();
    let job = s.jobs[0].clone();
    s.confirm(&job, "worlds/id/third.zip");
    assert!(s.trouble().is_none() && !s.alert_due(20 * DAY));
    // Failing again the same day is not said again.
    s.gave_up(&world_copy("b", "fourth.zip"), "S3 denied access.");
    assert!(s.trouble().is_some() && !s.alert_due(11 * DAY - 1) && s.alert_due(11 * DAY));
}

#[test]
fn a_full_queue_sheds_only_waiting_automatic_jobs_whose_source_was_removed() {
    let root = TestDir::new("offsite-stale");
    fs::create_dir(&root).unwrap();
    let present = root.join("config-20260131-122314.json");
    fs::write(&present, b"{}").unwrap();
    let hub = |name: &str| Item::Hub(root.join(name));
    // The parent of these sources can't be read, as with a disconnected backup share.
    let offline = |n: usize| Item::Hub(root.join("offline").join(format!("{n}.json")));
    let world = Item::World {
        dir: root.to_path_buf(),
        map: "TheIsland_WP".into(),
        endpoint: "local-player".into(),
        path: root.join("TheIsland_WP_25.11.2026_13.04.00.zip"),
    };
    assert!(hub("removed.json").gone() && world.gone());
    assert!(!Item::Hub(present.clone()).gone() && !offline(0).gone());
    assert!(!Item::Disaster.gone() && !Item::Test.gone());

    let mut s = saved();
    for (item, auto) in [
        (hub("removed.json"), true),
        (world, true),
        (hub("uploading.json"), true),
        (hub("promoted.json"), true),
        (hub("manual.json"), false),
        (Item::Hub(present), true),
        (Item::Disaster, true),
    ] {
        s.enqueue(item, auto).unwrap();
    }
    let active = Some(s.jobs[2].id.clone());
    for n in s.jobs.len()..LIMIT {
        s.enqueue(offline(n), true).unwrap();
    }
    assert!(s.enqueue(hub("newest.json"), true).is_err());
    assert!(s.enqueue(Item::Test, false).is_err());

    let gone: Vec<String> = s
        .waiting_auto(active.as_ref())
        .into_iter()
        .filter(|j| j.item.gone())
        .map(|j| j.id)
        .collect();
    assert_eq!(gone.len(), 3);
    // An operator asks for one of them while the worker inspects the files.
    s.enqueue(hub("promoted.json"), false).unwrap();
    let kept: Vec<String> = s.jobs[2..].iter().map(|j| j.id.clone()).collect();
    assert_eq!(s.shed(&gone, active.as_ref()), 2);
    assert_eq!(s.jobs.iter().map(|j| j.id.clone()).collect::<Vec<_>>(), kept);
    assert!(!s.jobs[1].auto && !s.jobs[2].auto);
    assert!(s.recent[0].contains("Removed 2 queued automatic copies"));
    assert_eq!(s.shed(&gone, None), 0);
    assert_eq!(s.recent.len(), 1);
    s.enqueue(hub("newest.json"), true).unwrap();
    s.enqueue(Item::Test, false).unwrap();
    assert_eq!(s.jobs.len(), LIMIT);
}

#[test]
fn confirmed_copies_are_kept_per_server_and_a_full_queue_reports_skips_once() {
    let world = |endpoint: &str, name: &str| Item::World {
        dir: "backups".into(),
        map: "TheIsland_WP".into(),
        endpoint: endpoint.into(),
        path: name.into(),
    };
    let copies = |s: &Saved, endpoint: &str| s.servers.iter().find(|c| c.endpoint == endpoint).unwrap().clone();
    let mut s = saved();
    s.note("Earlier cleanup warning".into());
    s.enqueue(world("a", "first.zip"), true).unwrap();
    s.enqueue(Item::Test, false).unwrap();
    let (first, test) = (s.jobs[0].clone(), s.jobs[1].clone());
    // A destination test proves access, not a copy of any server.
    s.confirm(&test, "checks/test.txt");
    assert!(s.latest_upload.is_none() && s.servers.is_empty());
    for n in s.jobs.len()..LIMIT {
        s.enqueue(Item::Hub(format!("{n}.json").into()), true).unwrap();
    }
    // A duplicate is already covered by its queued job, so it is not a skip.
    s.enqueue_auto(world("a", "first.zip"));
    assert!(s.servers.is_empty() && s.recent[0].ends_with("already queued."));
    s.enqueue_auto(world("a", "second.zip"));
    s.enqueue_auto(world("a", "third.zip"));
    s.enqueue_auto(world("b", "other.zip"));
    assert_eq!(s.jobs.len(), LIMIT);
    assert_eq!(s.recent.iter().filter(|r| r.ends_with(FULL)).count(), 1);
    assert!(s.recent.iter().any(|r| r.ends_with("Earlier cleanup warning")));
    assert_eq!((copies(&s, "a").skipped, copies(&s, "b").skipped), (2, 1));
    assert!(copies(&s, "a").last_skipped.contains("third.zip") && copies(&s, "a").confirmed.is_none());
    // A copy queued before the skips is confirmed without hiding them.
    s.confirm(&first, "ark/worlds/id/first.zip");
    assert!(s.latest_upload.as_deref().unwrap().ends_with("ark/worlds/id/first.zip"));
    assert!(copies(&s, "a").confirmed.unwrap().ends_with("first.zip"));
    assert_eq!(copies(&s, "a").skipped, 2);
    // Only a copy queued after them clears the count, and only for its own server.
    let later = Job {
        id: "99990101T000000Z-later".into(),
        ..first
    };
    s.confirm(
        &Job {
            auto: false,
            ..later.clone()
        },
        "ark/worlds/manual/old.zip",
    );
    assert_eq!(copies(&s, "a").skipped, 2);
    s.confirm(&later, "ark/worlds/later/first.zip");
    assert!(copies(&s, "a").skipped == 0 && copies(&s, "a").last_skipped.is_empty());
    assert_eq!(copies(&s, "b").skipped, 1);
    assert!(copies(&s, "b").confirmed.is_none());
}

#[test]
fn saves_respect_the_new_automatic_copy_settings_and_legacy_defaults() {
    let mut s: Saved = serde_json::from_str("{}").unwrap();
    let pending = || vec![Item::Hub("settings.json".into())];
    assert!(!s.after_save(pending(), false));
    assert!(s.servers.is_empty() && s.latest_upload.is_none() && s.recent.is_empty());
    s.settings.remote = "destination".into();
    s.settings.auto_hub = false;
    assert!(!s.after_save(pending(), false));
    s.settings.auto_hub = true;
    assert!(s.after_save(pending(), false));
    assert!(s.jobs.is_empty());
    assert_eq!(s.servers[0].skipped, 1);
    assert!(s.after_save(pending(), true));
    assert_eq!(s.jobs.len(), 1);
    assert!(s.jobs[0].auto);
    assert_eq!(s.servers[0].skipped, 1);
}

#[test]
fn a_lost_network_folder_fails_cleanly_and_the_same_job_succeeds_after_reconnect() {
    let root = TestDir::new("offsite-lost-share");
    let (dir, remote, offline) = (root.join("local"), root.join("remote"), root.join("offline"));
    fs::create_dir_all(&dir).unwrap();
    fs::create_dir_all(&remote).unwrap();
    let path = dir.join("TheIsland_WP_25.11.2026_13.04.00_Manual.zip");
    let mut zip = zip::ZipWriter::new(fs::File::create(&path).unwrap());
    zip.set_comment("ArkServerHub backup v1 owner=local-player").unwrap();
    zip.start_file("TheIsland_WP.ark", zip::write::SimpleFileOptions::default())
        .unwrap();
    zip.write_all(&vec![77; 150000]).unwrap();
    drop(zip.finish().unwrap());
    let original = fs::read(&path).unwrap();
    let mut s = saved();
    s.settings.region.clear();
    s.settings.encrypted = false;
    s.settings.remote = remote.to_string_lossy().into_owned();
    let item = Item::World {
        dir,
        map: "TheIsland_WP".into(),
        endpoint: "local-player".into(),
        path: path.clone(),
    };
    s.enqueue(item.clone(), true).unwrap();
    let send = || transfer::send(&s.jobs[0], &s.settings, &s.secrets, &Control::for_test());

    fs::rename(&remote, &offline).unwrap();
    let why = send().unwrap_err();
    assert!(why.contains("destination folder"), "{why}");
    assert!(!remote.exists(), "a lost share was recreated locally");
    assert_eq!(fs::read_dir(&offline).unwrap().count(), 0, "a partial file was left");
    // The source is intact, so the queued job is not stale and stays for its retry.
    assert!(!item.gone());
    assert_eq!(fs::read(&path).unwrap(), original);

    fs::rename(&offline, &remote).unwrap();
    let copy = remote.join(send().unwrap());
    assert_eq!(fs::read(&copy).unwrap(), original);
    assert_eq!(fs::read_dir(copy.parent().unwrap()).unwrap().count(), 1);
}

#[test]
fn recovery_passphrase_limits_count_characters_and_bound_untrimmed_bytes() {
    assert!(!Settings::valid_password(&"é".repeat(13)));
    assert!(Settings::valid_password(&"é".repeat(14)));
    assert!(!Settings::valid_password(&format!("{}{}", " ".repeat(1024), "a".repeat(14))));
}

#[test]
fn restricted_paths_secrets_and_disaster_consent() {
    let mut s = saved();
    for prefix in ["../abc", "/leading", "absolute:", "a//b", "CON", "a/b/..", "a\\b", "abc?query"] {
        s.settings.prefix = prefix.into();
        assert!(s.settings.validate(&s.secrets).is_err(), "{prefix}");
    }
    s.settings.prefix = "cluster_one/weekday".into();
    assert!(s.settings.validate(&s.secrets).is_ok());
    s.settings.encrypted = false;
    assert!(s.enqueue(Item::Disaster, false).is_err());
    s.settings.daily_disaster = true;
    assert!(s.settings.validate(&s.secrets).is_err());
    s.settings.daily_disaster = false;
    s.settings.endpoint = "https://example.org".into();
    let service = Service::default();
    service.0.lock().saved = s;
    let mut changed = service.settings();
    changed.endpoint = "https://different.example.org".into();
    assert!(service.apply(changed, Secrets::default()).is_err());
    assert!(service.settings().endpoint.contains("example.org"));
}

#[cfg(windows)]
#[test]
fn protected_queue_roundtrips_and_refuses_tampering() {
    let root = TestDir::new("offsite-persist");
    let mut s = saved();
    s.paused = true;
    s.enqueue(Item::Hub("example.json".into()), true).unwrap();
    s.persist_in(&root).unwrap();
    let path = root.join("offsite.v1");
    let text = fs::read_to_string(&path).unwrap();
    for secret in [&s.secrets.password, &s.secrets.secret_key, &s.settings.remote, &s.jobs[0].id] {
        assert!(!text.contains(secret));
    }
    let read = Saved::load_from(&root).unwrap();
    assert!(read.paused && read.jobs[0].auto);
    assert_eq!(read.jobs[0].id, s.jobs[0].id);
    fs::write(path, &text[..text.len() - 4]).unwrap();
    assert!(Saved::load_from(&root).is_err());
}

#[test]
fn nas_probe_creates_once_and_never_overwrites() {
    let root = TestDir::new("offsite-nas");
    fs::create_dir(&root).unwrap();
    let mut s = saved();
    s.settings.region.clear();
    s.settings.remote = root.to_string_lossy().into_owned();
    s.enqueue(Item::Test, false).unwrap();
    let send = || transfer::send(&s.jobs[0], &s.settings, &s.secrets, &Control::for_test());
    let path = root.join(send().unwrap());
    assert!(fs::read_to_string(&path).unwrap().contains("destination check"));
    fs::write(&path, b"keep").unwrap();
    assert!(send().is_err());
    assert_eq!(fs::read(&path).unwrap(), b"keep");
    assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
}

#[test]
fn encrypted_world_upload_and_private_recovery_leave_original_untouched() {
    verify_folder_round_trip(None);
}

#[test]
#[ignore = "requires a stopped Island world under HUB_DRILL_CLUSTER"]
fn stopped_worlds_encrypted_folder_drill() {
    let storage = std::env::var_os("HUB_DRILL_CLUSTER").unwrap_or_else(|| "target/b4-dragon/B4Storage".into());
    verify_folder_round_trip(Some(std::path::Path::new(&storage).join("B4Island/TheIsland_WP/TheIsland_WP.ark")));
}

fn verify_folder_round_trip(world: Option<std::path::PathBuf>) {
    let root = TestDir::new("offsite-roundtrip");
    let dir = root.join("local");
    let remote = root.join("remote");
    fs::create_dir_all(&dir).unwrap();
    fs::create_dir_all(&remote).unwrap();
    let path = dir.join("TheIsland_WP_25.11.2026_13.04.00_Manual.zip");
    let mut zip = zip::ZipWriter::new(fs::File::create(&path).unwrap());
    zip.set_comment("ArkServerHub backup v1 owner=local-player").unwrap();
    zip.start_file("TheIsland_WP.ark", zip::write::SimpleFileOptions::default())
        .unwrap();
    if let Some(world) = world {
        assert!(std::io::copy(&mut fs::File::open(world).unwrap(), &mut zip).unwrap() > 0);
    } else {
        zip.write_all(&vec![77; 150000]).unwrap();
    }
    drop(zip.finish().unwrap());
    let original = fs::read(&path).unwrap();
    let mut s = saved();
    s.settings.region.clear();
    s.settings.remote = remote.to_string_lossy().into_owned();
    s.enqueue(
        Item::World {
            dir,
            map: "TheIsland_WP".into(),
            endpoint: "local-player".into(),
            path: path.clone(),
        },
        false,
    )
    .unwrap();
    let key = transfer::send(&s.jobs[0], &s.settings, &s.secrets, &Control::for_test()).unwrap();
    let copy = remote.join(key);
    assert_eq!(copy.extension().unwrap(), "ashb");
    let mut header = [0; 4];
    fs::File::open(&copy).unwrap().read_exact(&mut header).unwrap();
    assert_eq!(&header, b"ASHB");
    let output = root.join("recovered.zip");
    assert!(transfer::decrypt_file(&copy, &output, "incorrect password", &Default::default()).is_err());
    assert!(!output.exists());
    transfer::decrypt_file(&copy, &output, &s.secrets.password, &Default::default()).unwrap();
    assert!(fs::read(&output).unwrap() == original);
    fs::write(&output, b"keep this file").unwrap();
    assert!(transfer::decrypt_file(&copy, &output, &s.secrets.password, &Default::default()).is_err());
    assert_eq!(fs::read(&output).unwrap(), b"keep this file");
    assert_eq!(fs::read_dir(&root).unwrap().count(), 3, "recovery left a temporary file");

    // A replacement installation has no upload receipts. List only the configured
    // folder, authenticate the download and never replace an existing file.
    let reader = Service::default();
    reader.0.lock().saved.settings = s.settings.clone();
    reader.0.lock().saved.secrets = s.secrets.clone();
    let list = reader.browse().unwrap();
    let browse::Outcome::Listed(mut page) = list.rx.recv_timeout(Duration::from_secs(20)).unwrap().unwrap() else {
        panic!()
    };
    assert_eq!(page.items.len(), 1);
    let entry = page.items.pop().unwrap();
    assert!(entry.encrypted);
    assert_eq!(entry.kind, browse::Kind::World);
    let download = root.join("browser.zip");
    let hour = Local::now().hour() as u8;
    reader.0.lock().saved.settings.quiet_start = hour;
    reader.0.lock().saved.settings.quiet_end = (hour + 2) % 24;
    assert!(reader
        .fetch(
            entry.clone(),
            s.secrets.password.clone(),
            browse::Action::Save(download.clone()),
            false
        )
        .is_err());
    let fetch = |password: &str| {
        let task = reader
            .fetch(entry.clone(), password.to_owned(), browse::Action::Save(download.clone()), true)
            .unwrap();
        task.rx.recv_timeout(Duration::from_secs(30)).unwrap()
    };
    assert!(fetch("wrong password").is_err());
    assert!(!download.exists());
    assert!(matches!(fetch(&s.secrets.password).unwrap(), browse::Outcome::Saved(_)));
    assert!(fs::read(&download).unwrap() == original);
    assert!(reader.settings().quiet_now());
    assert_eq!(reader.settings().kib_per_second, s.settings.kib_per_second);
    fs::write(&download, b"keep").unwrap();
    assert!(fetch(&s.secrets.password).is_err());
    assert_eq!(fs::read(&download).unwrap(), b"keep");

    let item = s.jobs.pop().unwrap().item;
    s.settings.encrypted = false;
    s.secrets = Secrets::default();
    s.enqueue(item, false).unwrap();
    let plain = transfer::send(&s.jobs[0], &s.settings, &s.secrets, &Control::for_test()).unwrap();
    let plain = remote.join(plain);
    assert_eq!(plain.file_name(), path.file_name());
    assert!(fs::read(plain).unwrap() == original);
    assert!(fs::read(path).unwrap() == original);
}

#[test]
fn a_failed_queue_write_blocks_restart_until_the_pending_changes_are_saved() {
    let service = Service::default();
    service.0.lock().generation = 1;
    assert!(service.busy() && !service.queue_save_failed());
    service.0.lock().status.check_error = Some(STORE_ERROR.into());
    assert!(service.busy() && service.queue_save_failed());
    service.0.lock().written = 1;
    assert!(!service.busy() && !service.queue_save_failed());
}

#[test]
fn an_unreadable_store_cannot_be_replaced_by_a_queue_action() {
    let service = Service::default();
    service.0.lock().status.load_failed = true;
    service.set_paused(true);
    service.cancel_all();
    assert_eq!(service.0.lock().generation, 0);
}

#[test]
fn provider_disconnect_truncation_and_cancelled_recovery_leave_no_partial_files() {
    let root = TestDir::new("offsite-disconnect");
    let (remote, offline, out) = (root.join("remote"), root.join("offline"), root.join("out"));
    fs::create_dir_all(&out).unwrap();
    let mut s = saved();
    s.settings.region.clear();
    s.settings.prefix.clear();
    s.settings.kib_per_second = 0;
    s.settings.remote = remote.to_string_lossy().into_owned();
    let password = s.secrets.password.clone();

    // A complete synthetic world copy, as the uploader would have published it.
    let name = "TheIsland_WP_25.11.2026_13.04.00_Manual.zip";
    let local = root.join(name);
    let mut zip = zip::ZipWriter::new(fs::File::create(&local).unwrap());
    zip.set_comment("ArkServerHub backup v1 owner=local-player").unwrap();
    zip.start_file("TheIsland_WP.ark", zip::write::SimpleFileOptions::default())
        .unwrap();
    zip.write_all(&vec![77; 150000]).unwrap();
    drop(zip.finish().unwrap());
    let original = fs::read(&local).unwrap();
    let folder = remote.join("worlds").join(transfer::id().unwrap());
    fs::create_dir_all(&folder).unwrap();
    let copy = folder.join(format!("{name}.ashb"));
    let mut encrypted = Vec::new();
    crypto::encrypt(&mut &original[..], original.len() as u64, &password)
        .unwrap()
        .read_to_end(&mut encrypted)
        .unwrap();
    fs::write(&copy, &encrypted).unwrap();

    let service = Service::default();
    service.0.lock().saved.settings = s.settings.clone();
    service.0.lock().saved.secrets = s.secrets.clone();
    let wait = Duration::from_secs(30);
    let list = || service.browse().unwrap().rx.recv_timeout(wait).unwrap();
    let Ok(browse::Outcome::Listed(mut page)) = list() else { panic!() };
    let entry = page.items.pop().unwrap();
    let saved_to = out.join("world.zip");
    let fetch_entry = |entry: &browse::Entry| {
        let action = browse::Action::Save(saved_to.clone());
        let task = service.fetch(entry.clone(), password.clone(), action, true).unwrap();
        task.rx.recv_timeout(wait).unwrap()
    };
    let fetch = || fetch_entry(&entry);
    let empty = || assert_eq!(fs::read_dir(&out).unwrap().count(), 0, "a partial file was left");

    // Disconnected after the operator selected a copy.
    fs::rename(&remote, &offline).unwrap();
    assert!(list().is_err());
    assert!(fetch().is_err());
    empty();
    fs::rename(&offline, &remote).unwrap();

    // The provider now holds only part of the selected copy.
    fs::write(&copy, &encrypted[..encrypted.len() / 2]).unwrap();
    assert!(fetch().is_err());
    empty();
    fs::write(&copy, &encrypted).unwrap();

    // Even a valid, same-size file with a different timestamp requires a fresh selection.
    fs::File::options()
        .write(true)
        .open(&copy)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000))
        .unwrap();
    assert!(matches!(fetch(), Err(why) if why.contains("changed")));
    empty();

    // Cancellation wins over a readable copy and the right password.
    let cancelled = std::sync::atomic::AtomicBool::new(true);
    let why = transfer::decrypt_file(&copy, &saved_to, &password, &cancelled).unwrap_err();
    assert!(why.contains("cancelled"), "{why}");
    empty();

    // Closing the Hub reaches a running manual recovery. Key derivation outlasts this call.
    service.recover(&copy, &saved_to, password.clone()).unwrap();
    service.cancel_recovery_test();
    let start = Instant::now();
    while service.status().checking && start.elapsed() < wait {
        thread::sleep(Duration::from_millis(5));
    }
    let state = service.0.lock();
    assert!(!state.status.checking && !state.recovering && state.cancel_test.is_none());
    assert!(state.status.check_error.as_deref().is_some_and(|e| e.contains("cancelled")));
    drop(state);
    empty();

    // A reconnected provider recovers normally after every failure above.
    let Ok(browse::Outcome::Listed(mut fresh)) = list() else { panic!() };
    assert!(matches!(fetch_entry(&fresh.items.pop().unwrap()), Ok(browse::Outcome::Saved(_))));
    assert_eq!(fs::read(&saved_to).unwrap(), original);
}

#[test]
fn a_copy_that_failed_for_the_last_time_is_reported() {
    let root = TestDir::new("offsite-gave-up");
    fs::create_dir_all(&root).unwrap();
    let path = root.join("TheIsland_WP_25.11.2026_13.04.00.zip");
    let mut zip = zip::ZipWriter::new(fs::File::create(&path).unwrap());
    zip.set_comment("ArkServerHub backup v1 owner=a").unwrap();
    zip.start_file("TheIsland_WP.ark", zip::write::SimpleFileOptions::default())
        .unwrap();
    zip.write_all(b"world").unwrap();
    drop(zip.finish().unwrap());
    let service = Service::default();
    {
        let mut s = service.0.lock();
        s.saved = saved();
        s.saved.settings.region.clear();
        s.saved.settings.auto_worlds = true;
        s.saved.settings.end_hour = s.saved.settings.start_hour; // At any hour.
        s.saved.settings.remote = root.join("not there").to_string_lossy().into_owned();
        let item = Item::World {
            dir: root.to_path_buf(),
            map: "TheIsland_WP".into(),
            endpoint: "a".into(),
            path,
        };
        s.saved.enqueue(item, true).unwrap();
        s.saved.jobs[0].attempts = 4;
    }
    assert!(service.trouble().is_none());
    let shared = service.0.clone();
    let worker = std::thread::spawn(move || run(shared));
    let until = Instant::now() + Duration::from_secs(20);
    while service.trouble().is_none() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    let trouble = service.trouble().expect("nobody would hear of it otherwise");
    assert_eq!(trouble.servers, ["a"]);
    service.0.lock().closing = true;
    service.0.wake.notify_all();
    worker.join().unwrap();
}
