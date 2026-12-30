thread_local! {
    /// Makes `launch` panic on this thread, as a bug there would.
    pub(super) static PANIC_IN_LAUNCH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Marks the install for repair during a start's probes on this thread, as a rollback failing meanwhile would.
    pub(super) static MARK_DURING_START: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Run once a wipe on this thread has its backup, as a change made while that took minutes.
    pub(super) static AFTER_WIPE_BACKUP: std::cell::Cell<Option<fn(&Engine)>> = const { std::cell::Cell::new(None) };
    /// Stands in for the free space of the backup drive on this thread.
    pub(super) static DRIVE_FREE: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    /// Stands in for `UPDATE_TURN_IDLE` on this thread.
    pub(super) static TURN_IDLE: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
    /// What the next launches on this thread run instead of the server's own program. Under its own name, as
    /// a copy named like the game could pass for another test's server (`install_process`).
    pub(super) static RUN_INSTEAD: std::cell::Cell<[Option<&'static str>; 2]> = const { std::cell::Cell::new([None; 2]) };
    /// Makes the next update on this thread panic.
    pub(super) static PANIC_IN_UPDATE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// What else happens during the next start's probes, or just before it is queued, on this thread.
    pub(super) static DURING_START: std::cell::Cell<Option<fn(&Engine)>> = const { std::cell::Cell::new(None) };
    /// The process that counts as listening there on this thread, as a child standing in for a game can't.
    pub(super) static LISTENS: std::cell::Cell<Option<(u32, SocketAddr)>> = const { std::cell::Cell::new(None) };
}

/// Folders on a drive that stopped answering: whatever reads one of them waits for as long as it is here.
static STALLED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

pub(super) fn wait_for_drive(folder: &Path) {
    while lock(&STALLED).iter().any(|there| there == folder) {
        thread::sleep(Duration::from_millis(10));
    }
}

/// Runs `program` (words split on spaces) in place of a Linux game unit's helper.
#[cfg(target_os = "linux")]
pub(super) fn spawn_instead(program: &str) -> io::Result<Process> {
    let mut words = program.split(' ');
    let child = std::process::Command::new(words.next().unwrap_or_default()).args(words).spawn()?;
    Process::open(child.id()).ok_or_else(|| io::Error::other("the stand-in ended at once"))
}

/// Whose work panics, on any thread: server ids, or the path of a shared download.
static TRIPS: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub(super) fn trip(what: &str) {
    let tripped = lock(&TRIPS).iter().any(|trip| trip == what);
    assert!(!tripped, "work that panics");
}

use super::imports::{files_a_copy_replaces, import_may_replace};
use super::official::{parse_official_status, OFFICIAL_STATUS_FAILED};
use super::players::{publish_list, write_whitelist_edits, PlayerListQueue};
use super::*;
use crate::paths::host::{key as path_key, Key as PathKey};
use crate::paths::TestDir;

#[test]
fn log_lines_reach_the_file_in_order_once_flushed() {
    let tag = format!("order-{}-{:?}", std::process::id(), Instant::now());
    for n in 0..50 {
        write_app_log("test", &format!("{tag} {n}"));
    }
    flush_app_log();
    let text = fs::read_to_string(app_log_path()).unwrap_or_default();
    let seen: Vec<&str> = text
        .lines()
        .filter_map(|line| line.split_once(&format!(" [Info][test] {tag} ")).map(|(_, n)| n))
        .collect();
    assert_eq!(seen, (0..50).map(|n| n.to_string()).collect::<Vec<_>>());
}

#[test]
fn a_line_saying_something_went_wrong_is_a_warning() {
    assert_eq!(level_of("The settings couldn't be saved"), LogLevel::Warning);
    assert_eq!(
        level_of("The check for a newer version of the app failed: timed out"),
        LogLevel::Warning
    );
    assert_eq!(level_of("Ark Server Hub 1.0 is starting."), LogLevel::Info);
}

#[test]
fn the_official_status_is_the_text_after_the_mark_without_tags() {
    let page = "[Status]\r\nSomething=1\r\n<b>ARK Official Server Network Status:</b> <font color=\"green\">Online</font>  \r\nOther=2\r\n";
    assert_eq!(parse_official_status(page), "Online");
    assert_eq!(
        parse_official_status("ARK Official Server Network Status: Maintenance, back at 5 <br>"),
        "Maintenance, back at 5"
    );
    assert_eq!(
        parse_official_status("ARK Official Server Network Status: a < b"),
        "a < b",
        "an unclosed bracket is text"
    );
    assert_eq!(parse_official_status("nothing useful here\nat all"), "Unknown");
    assert_eq!(parse_official_status(""), "Unknown");
}

#[test]
fn a_server_setup_that_cant_be_read_or_saved_is_not_reported_as_restored() {
    let root = TestDir::new("hub-setup-apply");
    let server = Server {
        name: "one".into(),
        folder: root.to_string_lossy().into_owned(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![server],
            ..Config::default()
        },
        false,
    );
    let staged = backup::Targets::of(&engine.server(0).unwrap()).staged_settings();
    fs::create_dir_all(&staged).unwrap();
    assert!(engine.apply_restored_settings(0).is_err(), "a staged setup that can't be read");
    fs::remove_dir(&staged).unwrap();
    engine.stage_settings(0).unwrap();
    engine.fail_saves.store(true, Ordering::SeqCst);
    assert!(engine.apply_restored_settings(0).is_err(), "settings that couldn't be saved");
    assert!(staged.is_file(), "stay staged");
    engine.fail_saves.store(false, Ordering::SeqCst);
    assert!(engine.apply_restored_settings(0).is_ok());
    assert!(!staged.exists(), "and are used up once saved");
}

#[test]
fn a_restored_server_setup_from_last_year_gets_this_years_event_dates() {
    let root = TestDir::new("hub-setup-dates");
    let server = Server {
        name: "one".into(),
        folder: root.to_string_lossy().into_owned(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![server],
            ..Config::default()
        },
        false,
    );
    let dates = |engine: &Engine, at: usize| {
        let event = &engine.server(0).unwrap().events[at];
        (event.start, event.end)
    };
    let (eggs, summer) = (dates(&engine, 1), dates(&engine, 3));
    {
        let mut config = engine.config();
        let events = &mut config.servers[0].events;
        (events[1].start, events[1].end) = ((4, 16), (4, 30));
        events[3].end = (8, 1);
    }
    engine.stage_settings(0).unwrap();
    engine.apply_restored_settings(0).unwrap();
    assert_eq!(dates(&engine, 1), eggs);
    assert_eq!(dates(&engine, 3), (summer.0, (8, 1)), "a date the owner chose stays");
}

#[test]
fn l2_a_wipe_skipped_as_the_app_opened_is_reported_loudly() {
    use crate::notices::Tone;
    let servers = vec![
        Server {
            name: "One".into(),
            endpoint: "one".into(),
            ..Server::default()
        },
        Server {
            name: "Two".into(),
            endpoint: "two".into(),
            next_wipe: Some("2099-01-01".into()),
            ..Server::default()
        },
    ];
    let engine = Engine::new(
        Config {
            servers,
            skipped_wipes: vec![1],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let notices = lock(&engine.notices);
    let bad: Vec<_> = notices.list().iter().filter(|n| n.tone == Tone::Bad).collect();
    assert!(
        bad.len() == 1 && bad[0].server == "Two" && bad[0].text.contains("2099-01-01"),
        "{bad:?}"
    );
    assert!(engine.config().skipped_wipes.is_empty(), "once");
}

#[test]
fn l3_a_restore_that_keeps_the_live_wipe_date_says_so() {
    let (root, server) = startable_alone("eng105-l3", "a");
    for (live, restored, said) in [
        (Some("2099-01-01"), Some("2098-01-01"), 1),
        (None, Some("2098-01-01"), 1),
        (Some("2099-01-01"), None, 1),
        (Some("2099-01-01"), Some("2099-01-01"), 0),
    ] {
        let dated = |date: Option<&str>| Server {
            next_wipe: date.map(str::to_string),
            ..server.clone()
        };
        let engine = saving_engine(&root, dated(restored));
        engine.stage_settings(0).unwrap();
        engine.config().servers[0].next_wipe = live.map(str::to_string);
        engine.apply_restored_settings(0).unwrap();
        assert_eq!(engine.server(0).unwrap().next_wipe.as_deref(), live);
        let log: Vec<String> = engine.live()[0].log.iter().filter(|line| line.contains("wipe")).cloned().collect();
        assert_eq!(log.len(), said, "{live:?} over {restored:?}: {log:?}");
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn the_official_status_fails_only_after_three_misses_in_a_row() {
    let engine = Engine::new(Config::default(), false);
    let mut misses = 0;
    engine.store_official_status(None, &mut misses);
    engine.store_official_status(None, &mut misses);
    assert_eq!(engine.official_status(), None, "two misses say nothing yet");
    engine.store_official_status(Some("ARK Official Server Network Status: Online".into()), &mut misses);
    for _ in 0..2 {
        engine.store_official_status(None, &mut misses);
    }
    assert_eq!(engine.official_status().as_deref(), Some("Online"), "a hit starts the count over");
    engine.store_official_status(None, &mut misses);
    assert_eq!(engine.official_status().as_deref(), Some(OFFICIAL_STATUS_FAILED));
}

#[test]
fn the_official_status_getter_is_empty_until_read() {
    let engine = Engine::new(Config::default(), false);
    assert_eq!(engine.official_status(), None);
    *lock(&engine.official_status) = Some(("Online".into(), Instant::now()));
    assert_eq!(engine.official_status().as_deref(), Some("Online"));
}

#[test]
fn a_timed_stop_is_planned_like_a_scheduled_one() {
    assert!(After::Timed.planned() && After::Scheduled.planned());
    assert!(!After::Restart.planned() && !After::UpdateRestart.planned() && !After::Nothing.planned());
}

#[test]
fn folder_work_waits_for_a_backup_and_backups_wait_for_folder_work() {
    let server = Server {
        folder: "server-with-backups".into(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![server],
            ..Config::default()
        },
        false,
    );
    engine.live()[0].backing_up = true;
    engine.run_busy(0, "Moving backups", |_| panic!("folder work must not start during a backup"));
    assert_eq!(engine.live()[0].state, State::Stopped);
    assert!(engine.live()[0].job.is_none());
    {
        let mut live = engine.live();
        live[0].backing_up = false;
        live[0].state = State::Busy;
    }
    engine.backup_now(0, true);
    assert!(!engine.live()[0].backing_up, "a backup must not use a folder while it is moving");
}

#[test]
fn force_stopping_a_cluster_covers_all_of_it_and_clears_its_queue() {
    let member = |skip: bool| Server {
        cluster_id: "main".into(),
        skip_multi: skip,
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![member(true), Server::default()],
            ..Config::default()
        },
        false,
    );
    lock(&engine.queue).push_back(Queued::Start(0));
    lock(&engine.queue).push_back(Queued::Start(1));
    engine.kill_cluster("main");
    assert_eq!(lock(&engine.queue).len(), 1, "only the other server stays queued");
}

#[test]
fn pressing_start_all_twice_lines_each_server_up_once() {
    let root = TestDir::new("hub-start-all");
    let server = Server {
        folder: root.to_string_lossy().into_owned(),
        ..Server::default()
    };
    fs::create_dir_all(server.win64()).unwrap();
    fs::write(server.server_exe(), "").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server],
            ..Config::default()
        },
        false,
    );
    let profile = engine.server(0).unwrap();
    engine.start_all_known(None, &[(profile.endpoint.clone(), "old folder".into())], &[true]);
    engine.start_all_known(None, &[("old id".into(), profile.folder.clone())], &[true]);
    assert!(lock(&engine.queue).is_empty(), "stale file checks cannot start a different profile");
    engine.live()[0].bulk_restart = Some(BulkRestart::new(false));
    engine.start_all_known(None, &[(profile.endpoint, profile.folder)], &[true]);
    assert!(
        engine.live()[0].bulk_restart.is_none(),
        "a stopped run's restart must not follow the new start"
    );
    assert_eq!(lock(&engine.queue).len(), 1);
    engine.start_all(None);
    engine.start_all(None);
    assert_eq!(lock(&engine.queue).len(), 1);
    lock(&engine.queue).clear();
    engine.set_state(0, State::Running);
    engine.start_all(None);
    assert!(lock(&engine.queue).is_empty(), "a running server isn't lined up to start");
}

#[test]
fn a_server_that_isnt_stopped_cant_be_moved_and_one_that_is_comes_back_stopped() {
    let engine = Engine::new(
        Config {
            servers: vec![Server::default()],
            ..Config::default()
        },
        false,
    );
    engine.set_state(0, State::Running);
    assert_eq!(
        engine.move_folder(0, "C:/anywhere").unwrap_err(),
        "Stop the server before moving it"
    );
    engine.set_state(0, State::Stopped);
    assert!(engine.move_folder(0, "relative").is_err());
    assert_eq!(engine.state_of(0), Some(State::Stopped), "the hold is always given back");
}

#[test]
fn removing_a_profile_stops_what_was_using_it() {
    let mut server = Server {
        dynamic_override: "Old".into(),
        dynamic_override_until: Some(9),
        dynamic_profiles: vec![crate::config::DynamicProfile {
            id: "stable-id".into(),
            name: "Old".into(),
            ..Default::default()
        }],
        ..Server::default()
    };
    server.events[0].profile = "Old".into();
    assert!(server.fix_live_settings());
    assert_eq!(server.dynamic_override_id, "stable-id");
    assert_eq!(server.events[0].profile_ids, ["stable-id"]);
    server.dynamic_profiles.clear();
    server.forget_profile("stable-id");
    assert!(server.dynamic_override_id.is_empty() && server.dynamic_override_until.is_none() && server.events[0].profile_ids.is_empty());
}
#[test]
fn list_copies_wait_for_the_source_edit_and_keep_later_target_edits() {
    const SOURCE: &str = "11111111111111111111111111111111";
    const TARGET: &str = "22222222222222222222222222222222";
    let root = TestDir::new("hub-list-turns");
    let source = root.join("source.txt");
    let target = root.join("target.txt");
    let queue: Arc<PlayerListQueue> = Arc::default();
    let (from, to) = ("source".to_string(), "target".to_string());
    let edit_source = queue.reserve(std::slice::from_ref(&from));
    let copy = queue.reserve(&[from, to.clone()]);
    let edit_target = queue.reserve(&[to]);
    let thread_source = source.clone();
    let thread_target = target.clone();
    let worker = thread::spawn(move || {
        copy.run(|| publish_list(&thread_target, &fs::read(&thread_source).unwrap()).unwrap());
        edit_target.run(|| write_whitelist_edits(&thread_target, &[(TARGET.into(), true)]).unwrap());
    });
    edit_source.run(|| write_whitelist_edits(&source, &[(SOURCE.into(), true)]).unwrap());
    worker.join().unwrap();
    assert_eq!(fs::read_to_string(&source).unwrap(), format!("{SOURCE}\r\n"));
    assert_eq!(fs::read_to_string(&target).unwrap(), format!("{SOURCE}\r\n{TARGET}\r\n"));
}

#[cfg(any(windows, target_os = "linux"))]
#[test]
fn a_settings_restore_keeps_both_profiles_waiting_edits_with_its_backup() {
    let root = TestDir::new("hub-settings-queue");
    fs::create_dir_all(&root).unwrap();
    let entry = |value: &str| ["Game.ini".into(), "S".into(), "Rate".into(), value.to_string()];
    let profile = |endpoint: &str, value: &str| Server {
        endpoint: endpoint.into(),
        pending_ini: vec![entry(value)],
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![profile("one", "1"), profile("two", "2")],
            ..Default::default()
        },
        false,
    );
    let safety = root.join("ConfigBackup_2026-01-02_03-04-05.zip");
    let note = backup::settings_queue_note(&safety);
    let files = ["Game.ini"];
    engine.keep_ini_queues(&[0, 1], &files, Some(&safety)).unwrap();
    let earlier = crate::config::QueuedEdits::load(&note).unwrap();
    assert_eq!(earlier.profiles["one"].ini, [entry("1")]);
    assert_eq!(earlier.profiles["two"].ini, [entry("2")]);
    // Fail the commit deterministically without changing the actual app's settings directory.
    assert!(engine
        .commit_ini_queues_with(&[0, 1], &files, Default::default(), |_| {
            crate::config::SaveOutcome::Disabled.require_persisted()
        })
        .is_err());
    assert_eq!(engine.config().servers[1].pending_ini, earlier.profiles["two"].ini);
    assert!(note.exists());
    engine
        .commit_ini_queues_with(&[0, 1], &files, Default::default(), |_| Ok(()))
        .unwrap();
    assert!(engine.config().servers.iter().all(|s| s.pending_ini.is_empty()));
    assert!(
        engine
            .commit_ini_queues_with(&[0], &files, earlier.clone(), |_| unreachable!())
            .is_err(),
        "never apply a foreign profile's note"
    );
    engine.commit_ini_queues_with(&[1, 0], &files, earlier, |_| Ok(())).unwrap();
    assert_eq!(engine.config().servers[0].pending_ini, [entry("1")]);
    assert_eq!(engine.config().servers[1].pending_ini, [entry("2")]);
}

#[test]
fn a_tool_setting_edit_keeps_what_the_app_queued_after_it_read_the_file() {
    let entry = |key: &str, value: &str| ["Game.ini".to_string(), "S".into(), key.into(), value.into()];
    let other_file = ["GameUserSettings.ini".to_string(), "ServerSettings".into(), "X".into(), "1".into()];
    let server = Server {
        endpoint: "one".into(),
        pending_ini: vec![entry("Rate", "1"), other_file.clone()],
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![server],
            ..Default::default()
        },
        false,
    );
    let seen = engine.server(0).unwrap();
    // Queued in the app while the tool was writing the file.
    engine.config().servers[0].pending_ini.push(entry("Speed", "2"));
    let queue = crate::config::QueuedEdits {
        files: vec![["Game.ini".into(), "[S]\r\nRate=3\r\n".into()]],
        ..Default::default()
    };
    engine.commit_ini_edit_with(0, "Game.ini", &seen, &[], queue, |_| Ok(())).unwrap();
    let stored = engine.server(0).unwrap();
    assert_eq!(stored.pending_files, [["Game.ini".to_string(), "[S]\r\nRate=3\r\n".into()]]);
    assert_eq!(
        stored.pending_ini,
        [other_file, entry("Speed", "2")],
        "the newer one still applies over the tool's file"
    );
}

#[test]
fn a_tool_setting_edit_is_refused_when_the_app_queued_a_whole_file_meanwhile() {
    let profile = |endpoint: &str| Server {
        endpoint: endpoint.into(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![profile("one"), profile("two")],
            ..Default::default()
        },
        false,
    );
    let seen = engine.server(0).unwrap();
    let queue = || crate::config::QueuedEdits {
        files: vec![["Game.ini".into(), "[S]\r\nRate=3\r\n".into()]],
        ..Default::default()
    };
    // Saved on the settings page of the running server between the tool's read and its commit.
    let raw = ["Game.ini".to_string(), "[S]\r\nRate=9\r\n".into()];
    engine.config().servers[0].pending_files.push(raw.clone());
    let refused = engine
        .commit_ini_edit_with(0, "Game.ini", &seen, &[1], queue(), |_| unreachable!("nothing is saved"))
        .unwrap_err();
    assert_eq!(refused.to_string(), crate::settings_file::PENDING_MEANWHILE);
    assert_eq!(
        engine.server(0).unwrap().pending_files,
        std::slice::from_ref(&raw),
        "the app's file still waits"
    );
    engine.config().servers[0].pending_files.clear();
    // Or on another server that shares the file.
    engine.config().servers[1].pending_files.push(raw.clone());
    let refused = engine
        .commit_ini_edit_with(0, "Game.ini", &seen, &[1], queue(), |_| unreachable!("nothing is saved"))
        .unwrap_err();
    assert_eq!(refused.to_string(), crate::settings_file::PENDING_ELSEWHERE);
    assert!(engine.server(0).unwrap().pending_files.is_empty());
}

#[test]
fn a_failed_save_of_a_tool_setting_edit_undoes_only_its_own_queue_change() {
    let entry = |key: &str, value: &str| ["Game.ini".to_string(), "S".into(), key.into(), value.into()];
    let other_file = ["GameUserSettings.ini".to_string(), "ServerSettings".into(), "X".into(), "1".into()];
    let server = Server {
        endpoint: "one".into(),
        pending_ini: vec![entry("Rate", "1"), other_file.clone()],
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![server],
            ..Default::default()
        },
        false,
    );
    let seen = engine.server(0).unwrap();
    let queue = crate::config::QueuedEdits {
        files: vec![["Game.ini".into(), "[S]\r\nRate=3\r\n".into()]],
        ..Default::default()
    };
    let failed = engine.commit_ini_edit_with(0, "Game.ini", &seen, &[], queue, |_| {
        // Queued in the app while the settings were being saved.
        engine.config().servers[0].pending_ini.push(entry("Speed", "2"));
        Err(io::Error::other("the disk is full"))
    });
    assert!(failed.is_err());
    let stored = engine.server(0).unwrap();
    assert!(stored.pending_files.is_empty(), "the tool's file is no longer queued");
    assert_eq!(
        stored.pending_ini,
        [entry("Rate", "1"), other_file, entry("Speed", "2")],
        "the app's change stays"
    );
}

#[test]
fn a_download_is_reused_while_it_holds_the_latest_build_and_never_by_a_file_check() {
    let now = Some(Instant::now());
    assert!(
        can_reuse_download(None, Some("5"), Some("5"), false),
        "however old, the latest build needs no download"
    );
    assert!(
        !can_reuse_download(now, Some("5"), Some("6"), false),
        "a newer build means going to Steam, however recent"
    );
    assert!(!can_reuse_download(now, None, Some("6"), false));
    assert!(!can_reuse_download(now, Some("5"), Some("5"), true));
    assert!(
        can_reuse_download(now, Some("5"), None, false),
        "with no answer from Steam, a recent download will do"
    );
    assert!(!can_reuse_download(None, Some("5"), None, false));
    let old = Instant::now().checked_sub(CACHE_REUSE + Duration::from_secs(1));
    assert!(old.is_none() || !can_reuse_download(old, Some("5"), None, false));
}

#[test]
fn the_shared_download_says_what_it_holds() {
    assert!(cache_text(true, true, true, Some("5"), Some("5")).starts_with("Being"));
    assert!(cache_text(false, true, true, Some("5"), Some("5")).contains("ready to copy"));
    assert!(cache_text(false, true, true, Some("5"), None).contains("ready to copy"));
    assert!(cache_text(false, true, true, Some("5"), Some("6")).contains("newer build"));
    assert!(cache_text(false, true, false, Some("5"), Some("5")).starts_with("Not finished"));
    assert!(cache_text(false, false, false, None, None).starts_with("Nothing"));
}

#[test]
fn update_all_says_what_it_did() {
    assert_eq!(update_all_text(3, 0, 0, true), "Updating 3 servers from one shared download.");
    assert_eq!(
        update_all_text(1, 2, 1, false),
        "Updating 1 server. 2 already up to date. 1 left out."
    );
    assert_eq!(update_all_text(2, 0, 0, false), "Updating 2 servers.");
    assert_eq!(update_all_text(0, 2, 0, true), "Nothing to update. 2 already up to date.");
    assert_eq!(update_all_text(0, 0, 2, true), "No servers can be updated right now. 2 left out.");
}

#[test]
fn updating_all_leaves_servers_on_the_latest_build_alone() {
    let root = TestDir::new("hub-current");
    let installed = |name: &str, build: &str| {
        let server = Server {
            folder: root.join(name).to_string_lossy().into_owned(),
            ..Server::default()
        };
        fs::create_dir_all(server.program().parent().unwrap()).unwrap();
        fs::write(server.program(), b"x").unwrap();
        let apps = root.join(name).join("steamapps");
        fs::create_dir_all(&apps).unwrap();
        fs::write(apps.join("appmanifest_2430930.acf"), format!("\"buildid\"\t\t\"{build}\"\n")).unwrap();
        server
    };
    let (current, old) = (installed("current", "5"), installed("old", "4"));
    let engine = Engine::new(
        Config {
            servers: vec![current.clone(), old.clone(), current.clone(), old.clone()],
            shared_cache: false,
            steamcmd_path: current.program().to_string_lossy().into_owned(),
            ..Config::default()
        },
        false,
    );
    engine.live()[0].state = State::Running;
    engine.live()[1].state = State::Running;
    assert_eq!(
        engine.running_to_update(None),
        2,
        "with no answer from Steam, nothing counts as up to date"
    );
    cache_public_release(&engine, "5");
    assert_eq!(engine.running_to_update(None), 1);
    engine.update_all(None);
    // Update all's worker begins the countdown, off the window's thread.
    assert!(within(Duration::from_secs(5), || engine.state_of(1) == Some(State::Stopping)));
    assert_eq!(engine.state_of(0), Some(State::Running), "nobody is kicked for nothing");
    assert_eq!(lock(&engine.queue).iter().map(Queued::index).collect::<Vec<_>>(), [3]);
    engine.live()[1].cancel.store(true, Ordering::Relaxed);
}

/// Two running servers, the first on build 5 and the second on build 4, with Steam's last answer (4) over a minute old.
fn update_all_fixture(name: &str, steamcmd: impl FnOnce(&Path) -> String) -> (PathBuf, Arc<Engine>) {
    let root = std::env::temp_dir().join(format!("hub-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let installed = |name: &str, build: &str| {
        let server = Server {
            name: name.into(),
            endpoint: name.into(),
            folder: root.join(name).to_string_lossy().into_owned(),
            ..Server::default()
        };
        fs::create_dir_all(server.program().parent().unwrap()).unwrap();
        fs::write(server.program(), b"x").unwrap();
        let apps = root.join(name).join("steamapps");
        fs::create_dir_all(&apps).unwrap();
        fs::write(apps.join("appmanifest_2430930.acf"), format!("\"buildid\"\t\t\"{build}\"\n")).unwrap();
        server
    };
    let servers = vec![installed("current", "5"), installed("old", "4")];
    let engine = Engine::new(
        Config {
            servers,
            steamcmd_path: steamcmd(&root),
            shared_cache: false,
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.live().iter_mut().for_each(|entry| entry.state = State::Running);
    *lock(&engine.latest_build) = Some((Instant::now().checked_sub(Duration::from_secs(61)).unwrap(), Some("4".into())));
    (root, engine)
}

#[test]
fn update_all_skips_running_servers_on_unknown_steam_releases() {
    let (root, engine) = update_all_fixture("update-all-unknown-release", |root| {
        let file = root.join("steamcmd.exe");
        fs::write(&file, b"x").unwrap();
        file.to_string_lossy().into_owned()
    });
    let path = root.join("current/steamapps/appmanifest_2430930.acf");
    let app_info = r#""2430930" { "depots" { "branches" { "public" { "buildid" "5" }
        "private" { "buildid" "6" "pwdrequired" "1" } "no-depot" { "buildid" "6" } }
        "2430931" { "manifests" { "public" { "gid" "55" } } } } }"#;
    *lock(&engine.latest_build) = Some((Instant::now(), Some("5".into())));
    *lock(&engine.steam_app_info) = Some((Instant::now(), app_info.into()));
    lock(&engine.update_line).working = true;
    for branch in ["private", "unknown", "no-depot"] {
        fs::write(
            &path,
            format!("\"AppState\" {{\n\"buildid\" \"5\"\n\"MountedConfig\" {{ \"BetaKey\" \"{branch}\" }}\n}}"),
        )
        .unwrap();
        engine.update_all(None);
        assert_eq!(*lock(&engine.pending_restarts), [1], "{branch}");
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn update_all_stops_when_steam_gives_no_answer_and_keeps_the_last_one() {
    // A file that can't be run stands in for a SteamCMD that can't answer.
    let (root, engine) = update_all_fixture("update-all-none", |root| {
        let file = root.join("steamcmd.exe");
        fs::write(&file, b"x").unwrap();
        file.to_string_lossy().into_owned()
    });
    assert!(
        engine.update_all_asks_steam(None),
        "the window waits for the answer before it counts"
    );
    assert!(within(Duration::from_secs(5), || lock(&engine.toasts)
        .iter()
        .any(|t| t.contains("Steam didn't say"))));
    assert!(lock(&engine.update_all_ask).is_empty(), "nothing to confirm");
    lock(&engine.toasts).clear();
    engine.update_all(None);
    assert!(within(Duration::from_secs(5), || lock(&engine.toasts)
        .iter()
        .any(|t| t.contains("Steam didn't say"))));
    assert!(
        (0..2).all(|i| engine.state_of(i) == Some(State::Running)),
        "nobody is kicked for nothing"
    );
    assert!(lock(&engine.pending_restarts).is_empty());
    assert!(
        lock(&engine.latest_build)
            .as_ref()
            .is_some_and(|(_, latest)| latest.as_deref() == Some("4")),
        "what was known stays"
    );
    // One that failed the last time is asked again, too.
    *lock(&engine.latest_build) = Some((Instant::now(), None));
    lock(&engine.toasts).clear();
    engine.update_all(None);
    assert!(within(Duration::from_secs(5), || lock(&engine.toasts)
        .iter()
        .any(|t| t.contains("Steam didn't say"))));
    assert!((0..2).all(|i| engine.state_of(i) == Some(State::Running)));
    // Nor does anything happen before its first answer.
    *lock(&engine.latest_build) = None;
    lock(&engine.toasts).clear();
    assert!(engine.update_all_asks_steam(None));
    assert!(within(Duration::from_secs(5), || lock(&engine.toasts)
        .iter()
        .any(|t| t.contains("Steam didn't say"))));
    lock(&engine.toasts).clear();
    engine.update_all(None);
    assert!(within(Duration::from_secs(5), || lock(&engine.toasts)
        .iter()
        .any(|t| t.contains("Steam didn't say"))));
    assert!((0..2).all(|i| engine.state_of(i) == Some(State::Running)));
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn update_all_goes_by_steams_new_answer() {
    let (root, engine) = update_all_fixture("update-all-fresh", |root| {
        let file = root.join("steamcmd.bat");
        fs::write(&file, format!("@echo off\r\necho {TEST_STEAM_APP_INFO}\r\n")).unwrap();
        file.to_string_lossy().into_owned()
    });
    // Another test may be running its own SteamCMD, which only one can at a time, so a refusal is asked again.
    let until = |done: &dyn Fn() -> bool, ask: &dyn Fn()| {
        ask();
        within(Duration::from_secs(5), || {
            let refused = {
                let mut toasts = lock(&engine.toasts);
                let refused = toasts.iter().any(|t| t.contains("Steam didn't say"));
                if refused {
                    toasts.clear();
                }
                refused
            };
            if refused {
                ask();
            }
            done()
        })
    };
    assert!(until(&|| !lock(&engine.update_all_ask).is_empty(), &|| assert!(
        engine.update_all_asks_steam(Some(""))
    )));
    assert!(
        matches!(&lock(&engine.update_all_ask)[..], [(Some(cluster), at)] if cluster.is_empty() && at.elapsed() < Duration::from_secs(20))
    );
    assert!(!engine.update_all_asks_steam(None), "the answer is new now");
    assert_eq!(engine.running_to_update(None), 1, "so the count is exact");
    engine.config().servers[1].missing_secrets.push("x".into());
    assert_eq!(engine.running_to_update(None), 0, "and leaves out one that is left running");
    engine.config().servers[1].missing_secrets.clear();
    *lock(&engine.latest_build) = Some((Instant::now().checked_sub(Duration::from_secs(61)).unwrap(), Some("4".into())));
    assert!(until(&|| engine.state_of(1) == Some(State::Stopping), &|| engine.update_all(None)));
    assert_eq!(engine.state_of(0), Some(State::Running), "it has the build Steam named");
    engine.live()[1].cancel.store(true, Ordering::Relaxed);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn the_reason_a_server_stays_down_is_said_even_after_it_was_left_running() {
    let engine = held_fixture();
    engine.live()[0].state = State::Running;
    assert!(!engine.stop_if(0, 5, "", After::Scheduled, |_| true));
    assert!(!engine.stop_if(0, 5, "", After::Scheduled, |_| true));
    let told = |words: &str| lock(&engine.notices).list().iter().filter(|n| n.text.contains(words)).count();
    assert_eq!((told("left running"), told("isn't started without it")), (1, 1));
    assert_eq!(lock(&engine.toasts).len(), 1, "a planned restart doesn't toast again");
    // It crashes, and keep running finds it down.
    engine.live()[0].state = State::Stopped;
    engine.tell_held(0, &engine.server(0).unwrap().start_hold().unwrap(), false, false);
    assert_eq!(
        lock(&engine.notices)
            .list()
            .iter()
            .filter(|n| n.server == "Held" && !n.text.contains("left running"))
            .count(),
        1
    );
}

#[test]
fn a_failed_download_drops_the_updates_waiting_behind_it() {
    let engine = Engine::new(
        Config {
            servers: vec![Server::default(); 3],
            ..Config::default()
        },
        false,
    );
    lock(&engine.queue).extend([Queued::Update(0, false), Queued::UpdateStart(1, 0), Queued::Restart(2)]);
    engine.give_up_queued_updates();
    let queue = lock(&engine.queue);
    assert_eq!(queue.len(), 2);
    assert!(
        matches!(queue[0], Queued::StartOnly(1)),
        "a server stopped for the update still comes back, without asking for the update again"
    );
    assert!(matches!(queue[1], Queued::Restart(2)));
}

#[test]
fn the_cache_resets_after_two_failed_downloads_in_a_row() {
    let failures = AtomicU32::new(0);
    assert!(!cache_needs_reset(&failures, false));
    assert!(cache_needs_reset(&failures, false));
    assert!(!cache_needs_reset(&failures, false), "the count starts again after a reset");
    assert!(!cache_needs_reset(&failures, true));
    assert!(!cache_needs_reset(&failures, false), "a good download starts the count again");
}

#[test]
fn stopping_a_group_clears_its_waiting_work_and_restarts_come_back_through_the_queue() {
    let mut config = Config::default();
    config.servers.push(Server::default());
    let engine = Engine::new(config, false);
    lock(&engine.queue).extend([Queued::Update(0, false), Queued::Start(7)]);
    engine.stop_all(None, 0, "", After::Nothing);
    assert_eq!(engine.queued(), 1, "only the other server's work stays");
    let server = engine.server(0).unwrap();
    let day = Local::now().date_naive();
    lock(&engine.pending_restarts).push(0);
    engine.after_stop(0, &server, After::QueueUpdateRestart, day, None);
    assert!(matches!(lock(&engine.queue).back(), Some(Queued::UpdateStart(0, _))));
    lock(&engine.pending_restarts).push(0);
    engine.after_stop(0, &server, After::QueueRestart, day, None);
    assert_eq!(engine.queued(), 2, "a server already waiting isn't added twice");
    engine.cancel_restarts();
    assert_eq!(engine.queued(), 1, "the other server's start stays");
    engine.after_stop(0, &server, After::QueueRestart, day, None);
    assert_eq!(engine.queued(), 1, "a cancelled restart stays stopped");
}

#[test]
fn cancelling_every_countdown_does_not_hang() {
    let mut config = Config::default();
    config.servers.push(Server::default());
    let engine = Engine::new(config, false);
    engine.live()[0].state = State::Stopping;
    engine.live()[0].in_countdown = true;
    engine.cancel_countdowns();
    assert!(engine.live()[0].cancel.load(Ordering::Relaxed));
}

#[test]
fn the_countdown_follows_what_was_decided_as_the_stop_was_reserved() {
    // Countdowns were switched on after a stop was reserved without one, so no cancel was offered.
    let engine = Engine::new(
        Config {
            servers: vec![Server::default()],
            stop_countdown: true,
            ..Config::default()
        },
        false,
    );
    let server = engine.server(0).unwrap();
    let began = Instant::now();
    let run = ActiveRun::capture(0, &server, &engine.live()[0]);
    assert!(engine.countdown(&run, &server, (None, None), "", After::Nothing, |_| true));
    assert!(began.elapsed() < Duration::from_secs(1), "no countdown nobody could cancel");
    assert!(engine.live()[0].log.iter().any(|line| line.contains("Skipping the countdown")));
}

#[test]
fn a_stop_that_skips_its_countdown_has_nothing_to_cancel() {
    let engine = Engine::new(
        Config {
            servers: vec![Server::default()],
            stop_countdown: false,
            ..Config::default()
        },
        false,
    );
    assert!(
        !counts_down(engine.countdown_minutes(5, After::Nothing)),
        "countdowns are switched off"
    );
    assert!(
        !counts_down(engine.countdown_minutes(0, After::Scheduled)),
        "a zero minute countdown"
    );
    assert!(
        counts_down(engine.countdown_minutes(5, After::Scheduled)),
        "scheduled restarts always count down"
    );
}

#[test]
fn a_detached_game_is_matched_on_the_port_the_run_was_launched_on() {
    let server = Server {
        port: 7777,
        ..Server::default()
    };
    assert_eq!(
        launched_port("TheIsland_WP?listen?Port=7790?QueryPort=27015", &server),
        7790,
        "set by launch options"
    );
    assert_eq!(
        launched_port("", &server),
        launch::effective(&server).port,
        "no line known: what it launches with now"
    );
}

#[test]
fn cancelling_countdowns_leaves_starts_and_finished_countdowns_alone() {
    let engine = Engine::new(
        Config {
            servers: vec![Server::default(), Server::default(), Server::default()],
            ..Config::default()
        },
        false,
    );
    {
        let mut live = engine.live();
        live[0].state = State::Starting; // being launched
        live[1].state = State::Stopping; // its countdown is over: saving, then the restart
        live[2].state = State::Stopping;
        live[2].in_countdown = true;
    }
    engine.cancel_countdowns();
    engine.cancel_countdown(1);
    let live = engine.live();
    assert!(!live[0].cancel.load(Ordering::Relaxed), "the launch goes ahead");
    assert!(!live[1].cancel.load(Ordering::Relaxed), "the restart after the save goes ahead");
    assert!(live[2].cancel.load(Ordering::Relaxed), "the countdown is called off");
}

#[test]
fn external_world_copy_keeps_or_moves_the_complete_world_selection() {
    let root = TestDir::new("import-custom-world");
    let source = root.join("manager/install");
    let target = root.join("destination");
    let mut config = import_fixture();
    let dest = &mut config.servers[0];
    dest.folder = target.to_string_lossy().into_owned();
    dest.backup_dir.clear();
    dest.map = "TheIsland_WP".into();
    dest.cluster_id = "old".into();
    dest.cluster_dir = root.join("old").display().to_string();
    dest.extra_args = "?ServerPVE=true?AltSaveDirectoryName=OldWorld -NoAI".into();
    let endpoint = dest.endpoint.clone();
    let engine = Engine::new(config, false);
    engine.use_test_settings_target(&root.join("config.json"));
    let path = "ShooterGame/Saved/ImportedWorld/Aberration_WP/world.ark";
    for dir in [&source, &target] {
        fs::create_dir_all(dir.join(path).parent().unwrap()).unwrap();
    }
    fs::write(source.join(path), "new").unwrap();
    fs::write(target.join(path), "old").unwrap();
    let extra = "ShooterGame/Saved/Unknown/Other/world.ark";
    fs::create_dir_all(source.join(extra).parent().unwrap()).unwrap();
    fs::write(source.join(extra), "other").unwrap();
    fs::write(root.join("manager/Settings.config"),r#"{"ServerMap":"Aberration_WP","ClusterID":"new","UserCommandLine":"?AltSaveDirectoryName=ImportedWorld -mods=1234 -activeevent=TurkeyTrial"}"#).unwrap();
    for keep in [true, false] {
        let (tx, rx) = mpsc::channel();
        engine
            .import_files_reported(&endpoint, source.clone(), keep, None, Some(tx))
            .unwrap()
            .join()
            .unwrap();
        assert!(rx.recv().unwrap());
        let stored = engine.server(0).unwrap();
        assert_eq!(stored.mods, vec![1234]);
        assert_eq!(stored.active_event, "TurkeyTrial");
        assert_eq!(fs::read_to_string(target.join(path)).unwrap(), if keep { "old" } else { "new" });
        assert_eq!(target.join(extra).exists(), !keep);
        assert_eq!(stored.map, if keep { "TheIsland_WP" } else { "Aberration_WP" });
        assert_eq!(stored.cluster_id, if keep { "old" } else { "new" });
        assert_eq!(
            launch::alt_save_folder(&stored.extra_args).unwrap(),
            if keep { "OldWorld" } else { "ImportedWorld" }
        );
        assert!(stored.extra_args.contains("ServerPVE=true"));
        if !keep {
            assert!(same_folder(Path::new(&stored.cluster_dir), &root));
        }
    }
}

#[test]
fn copied_settings_are_not_taken_on_when_the_settings_file_cant_be_read() {
    let root = TestDir::new("hub-copied-unreadable");
    let mut config = Config::default();
    config.servers.push(Server {
        folder: root.join("Mine").to_string_lossy().into_owned(),
        server_password: "own".into(),
        ..Server::default()
    });
    let engine = Engine::new(config, false);
    let server = engine.server(0).unwrap();
    fs::create_dir_all(server.ini_dir().join("GameUserSettings.ini")).unwrap();
    let taken = engine.adopt_imported_settings(&server, Some(&root.join("Source")));
    assert_eq!(
        format!("{taken:?}"),
        "false",
        "the copy must report that its settings weren't taken on"
    );
    assert_eq!(engine.config().servers[0].server_password, "own");
}

#[test]
fn a_bulk_import_skips_a_server_whose_settings_file_cant_be_read() {
    let root = TestDir::new("hub-adopt-unreadable");
    let engine = Engine::new(Config::default(), false);
    // A folder where the file should be can't be read, like a file another program holds.
    let ini = Server {
        folder: root.join("Locked").to_string_lossy().into_owned(),
        ..Server::default()
    }
    .ini_dir();
    fs::create_dir_all(ini.join("GameUserSettings.ini")).unwrap();
    let result = engine.adopt("Locked", &root.join("Locked"));
    assert!(engine.config().servers.is_empty(), "it would start with a blank join password");
    assert!(format!("{result:?}").contains("Locked"), "the result must name it: {result:?}");
    assert!(
        engine.adopt("Missing", &root.join("Missing")).is_ok(),
        "a server with no settings file yet still comes in"
    );
    assert_eq!(engine.config().servers.len(), 1);
}

/// Install folders for an import to find, the last of them already in the app: one with settings, one with no
/// install yet, one whose settings file can't be read and the last, whose console port the first one names too.
fn importable(name: &str, files: &str) -> (PathBuf, Arc<Engine>) {
    let root = std::env::temp_dir().join(format!("hub-{name}-{}", crate::config::new_id()));
    let install = |server: &str| Server {
        folder: root.join("servers").join(server).join(files).to_string_lossy().into_owned(),
        ..Server::default()
    };
    for server in ["Alpha", "Beta", "Gamma", "Delta"] {
        fs::create_dir_all(root.join("servers").join(server)).unwrap();
        fs::write(root.join("servers").join(server).join("Settings.config"), "{}").unwrap();
    }
    fs::create_dir_all(install("Alpha").ini_dir()).unwrap();
    fs::write(
        install("Alpha").ini_dir().join("GameUserSettings.ini"),
        "[ServerSettings]\r\nRCONPort=27020\r\n",
    )
    .unwrap();
    fs::create_dir_all(install("Gamma").ini_dir().join("GameUserSettings.ini")).unwrap();
    fs::create_dir_all(install("Delta").ini_dir()).unwrap();
    let here = Server {
        name: "Delta".into(),
        endpoint: "here".into(),
        port: 7777,
        rcon_port: 27020,
        ..install("Delta")
    };
    let engine = Engine::new(
        Config {
            servers: vec![here],
            ..Config::default()
        },
        false,
    );
    engine.use_test_settings_target(&root.join("app").join("config.json"));
    (root, engine)
}

fn named(engine: &Engine) -> Vec<String> {
    engine.config().servers.iter().map(|s| s.name.clone()).collect()
}

#[test]
fn an_arkasm_import_adds_the_servers_that_are_not_here_yet() {
    let (root, engine) = importable("eng122-arkasm", "Server Files");
    let backup = root.join("MasterSettings.config");
    let settings = serde_json::json!({
        "AllServersFolder": root.join("servers"), "ServerFilesFolderName": "Server Files",
        "LastActiveServerFolderPath": root.join("servers").join("Beta"),
    });
    fs::write(&backup, settings.to_string()).unwrap();
    let said = engine.restore_arkasm(&backup, true, false).unwrap();
    assert!(said.starts_with("ArkASM's settings were restored, with 2 servers added. Check each one before starting it. 1 more was already here. 1 of the new ones has no installed files yet, so update it before starting. Another server already uses console port 27020, so Alpha gets "), "{said}");
    assert!(
        said.contains(". Not added, as GameUserSettings.ini couldn't be read: Gamma ("),
        "{said}"
    );
    assert_eq!(said.matches("Alpha").count(), 1, "{said}");
    assert_eq!(named(&engine), ["Delta", "Alpha", "Beta"], "in the order they were found");
    assert_eq!(engine.live().len(), 3);
    let beta = engine.server(2).unwrap().folder;
    assert_eq!(engine.config().last_server, beta);
    assert!(
        fs::read_to_string(root.join("app").join("config.json")).unwrap().contains("Alpha"),
        "saved"
    );
    // Once more: what is here stays, and the one that can't be read is still left out.
    let said = engine.restore_arkasm(&backup, true, false).unwrap();
    assert!(
        said.starts_with(
            "ArkASM's settings were restored, but no servers were added. Not added, as GameUserSettings.ini couldn't be read: Gamma ("
        ),
        "{said}"
    );
    fs::remove_dir_all(root.join("servers").join("Gamma")).unwrap();
    let said = engine.restore_arkasm(&backup, true, false).unwrap();
    assert!(
        said.starts_with("ArkASM's settings were restored. All 3 of its servers were already here."),
        "{said}"
    );
    assert_eq!(named(&engine), ["Delta", "Alpha", "Beta"]);
    // Only the app's own settings: no server is looked at.
    let said = engine.restore_arkasm(&backup, false, false).unwrap();
    assert!(
        said.starts_with("ArkASM's app settings were imported into this app's own settings. Your servers were left as they are."),
        "{said}"
    );
    fs::remove_dir_all(root).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn server_import_refuses_unmapped_arkasm_paths() {
    let root = TestDir::new("import-arkasm-foreign");
    assert!(crate::arkasm_db::home().is_none());
    let foreign = root.join(r"C:\Windows\Servers");
    fs::create_dir_all(foreign.join("Alpha")).unwrap();
    fs::write(foreign.join("Alpha/Settings.config"), "{}").unwrap();
    let backup = root.join("MasterSettings.config");
    let original = serde_json::json!({"AllServersFolder": foreign, "ServerFilesFolderName": "Server Files"}).to_string();
    fs::write(&backup, &original).unwrap();
    let engine = Engine::new(Config::default(), false);
    engine.use_test_settings_target(&root.join("config.json"));
    let preview = engine
        .preview_manager_import(&ManagerImport::ArkAsm {
            path: Some(backup.clone()),
            servers: true,
        })
        .unwrap();
    assert!(preview.servers.is_empty());
    assert_eq!(preview.unmapped, [format!("AllServersFolder: {}", foreign.display())]);
    let message = engine.restore_arkasm(&backup, true, false).unwrap();
    assert!(message.contains("Map these paths"), "{message}");
    assert!(engine.config().servers.is_empty());
    assert_eq!(fs::read_to_string(backup).unwrap(), original);
}

#[cfg(target_os = "linux")]
#[test]
fn server_import_refuses_unmapped_asadm_paths() {
    let root = TestDir::new("import-asadm-foreign");
    let foreign = root.join(r"C:\Windows\Servers");
    fs::create_dir_all(&foreign).unwrap();
    let list = root.join("profils.json");
    let original = serde_json::json!([{"Name": "Alpha", "ServerPath": foreign}]).to_string();
    fs::write(&list, &original).unwrap();
    let engine = Engine::new(Config::default(), false);
    engine.use_test_settings_target(&root.join("config.json"));
    let preview = engine
        .preview_manager_import(&ManagerImport::AsaDedicatedManager(Some(root.to_path_buf())))
        .unwrap();
    assert!(preview.servers.is_empty());
    assert_eq!(preview.unmapped, [format!("ServerPath: {}", foreign.display())]);
    let message = engine.import_asadm(&root).unwrap();
    assert!(message.contains("Map these paths"), "{message}");
    assert!(engine.config().servers.is_empty());
    assert_eq!(fs::read_to_string(list).unwrap(), original);
}

#[cfg(target_os = "linux")]
#[test]
fn server_import_backup_match_respects_case() {
    let root = TestDir::new("import-case");
    let backed_up = [path_key(&root.join("World.ark"))].into_iter().collect();
    assert!(!import_may_replace(&root, &backed_up, &root.join("world.ark")));
}

#[cfg(target_os = "linux")]
#[test]
fn server_import_uses_the_ini_even_if_a_manager_path_needs_mapping() {
    let root = TestDir::new("import-copy-manager-path");
    let (source, destination) = (root.join("source"), root.join("destination"));
    let mut config = import_fixture();
    let server = &mut config.servers[0];
    server.folder = destination.to_string_lossy().into_owned();
    let endpoint = server.endpoint.clone();
    fs::create_dir_all(&destination).unwrap();
    let incoming = Server {
        folder: source.to_string_lossy().into_owned(),
        ..Server::default()
    };
    fs::create_dir_all(incoming.ini_dir()).unwrap();
    fs::write(
        incoming.ini_dir().join("GameUserSettings.ini"),
        "[SessionSettings]\nSessionName=Copied INI\n",
    )
    .unwrap();
    let profile = source.join("Profile").join("serverProfil.json");
    fs::create_dir_all(profile.parent().unwrap()).unwrap();
    let original = br#"{"EnableCluster":true,"EnableClusterCustomPath":true,"ClutserPath":"C:\\Clusters"}"#;
    fs::write(&profile, original).unwrap();
    let engine = Engine::new(config, false);
    engine.use_test_settings_target(&root.join("config.json"));
    engine
        .keep_notices(root.join("notices.json"))
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    engine.import_files(&endpoint, source, false).unwrap().join().unwrap();
    assert_eq!(engine.server(0).unwrap().session_name, "Copied INI");
    assert_eq!(fs::read(profile).unwrap(), original);
    assert_eq!(fs::read(destination.join("Profile").join("serverProfil.json")).unwrap(), original);
    assert_import_notice(
        &root,
        r"Copied the files into Alpha. The source's manager settings were left out. Map these paths before importing the affected items: ClutserPath: C:\Clusters",
    );
}

#[test]
fn server_import_keeps_copy_success_as_a_notice() {
    let root = TestDir::new("import-copy-notice");
    let mut config = import_fixture();
    let server = &mut config.servers[0];
    server.folder = root.join("destination").to_string_lossy().into_owned();
    server.backup_dir.clear();
    let endpoint = server.endpoint.clone();
    let port = server.port;
    fs::create_dir_all(server.ini_dir()).unwrap();
    let ini = server.ini_dir().join("GameUserSettings.ini");
    let source = root.join("source");
    let incoming = Server {
        folder: source.to_string_lossy().into_owned(),
        ..Server::default()
    };
    let exe = incoming.server_exe();
    fs::create_dir_all(exe.parent().unwrap()).unwrap();
    fs::write(&exe, b"test executable").unwrap();
    fs::create_dir_all(incoming.ini_dir()).unwrap();
    let incoming_ini = incoming.ini_dir().join("GameUserSettings.ini");
    let contents = b"[SessionSettings]\r\nSessionName=Imported from another server\r\n";
    fs::write(&incoming_ini, contents).unwrap();
    let modified = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    fs::File::options()
        .write(true)
        .open(&incoming_ini)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    let engine = Engine::new(config, false);
    engine.use_test_settings_target(&root.join("config.json"));
    let preview = engine.preview_file_import(exe.parent().unwrap()).unwrap();
    assert_eq!(preview.source, source);
    assert!(preview.problem.is_none());
    let (entered, release) = pause_server_import(&engine, &root);
    assert!(
        engine.import_files("0", source.clone(), true).is_err(),
        "a row number is not an endpoint"
    );
    let caller = engine.clone();
    let worker = caller.import_files(&endpoint, source, true).unwrap();
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    drop(caller);
    assert_eq!(engine.import_progress(), Some("Copying server files"));
    assert!(!ini.exists());
    release.send(()).unwrap();
    worker.join().unwrap();
    let persisted: serde_json::Value = serde_json::from_slice(&fs::read(root.join("config.json")).unwrap()).unwrap();
    let stored = &persisted["servers"][0];
    assert_eq!(stored["endpoint"], endpoint);
    assert_eq!(stored["port"], port);
    assert_eq!(stored["session_name"], "Imported from another server");
    assert_eq!(fs::read(&ini).unwrap(), contents);
    assert_eq!(fs::metadata(&ini).unwrap().modified().unwrap(), modified);
    assert_import_notice(&root, "Copied the files into Alpha.");
}

fn import_fixture() -> Config {
    serde_json::from_str(include_str!("../golden/config_legacy.json")).unwrap()
}

fn pause_server_import(engine: &Arc<Engine>, dir: &Path) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    engine
        .keep_notices(dir.join("notices.json"))
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    let (entered, ready) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    *lock(&engine.before_import) = Some(Box::new(move || {
        entered.send(()).unwrap();
        wait.recv().unwrap();
    }));
    (ready, release)
}

fn assert_import_notice(root: &Path, text: &str) {
    let mut notices = crate::notices::Notices::default();
    notices.bring_back(&fs::read(root.join("notices.json")).unwrap()).unwrap();
    assert!(
        notices
            .list()
            .iter()
            .any(|notice| notice.tone == crate::notices::Tone::Good && notice.text.starts_with(text)),
        "{:?}",
        notices.list().iter().map(|notice| &notice.text).collect::<Vec<_>>()
    );
}

#[test]
fn server_import_arkasm_survives_disconnection() {
    manager_import_survives_disconnection(true);
}

#[test]
fn server_import_asadm_survives_disconnection() {
    manager_import_survives_disconnection(false);
}

#[test]
fn server_import_adopts_an_install_after_the_wizard_closes() {
    let root = TestDir::new("import-wizard-host");
    let folder = root.join("Install");
    let selected = Server {
        name: "Existing".into(),
        folder: folder.to_string_lossy().into_owned(),
        ..Server::default()
    };
    let exe = selected.server_exe();
    fs::create_dir_all(exe.parent().unwrap()).unwrap();
    fs::create_dir_all(selected.ini_dir()).unwrap();
    fs::write(exe, b"test executable").unwrap();
    fs::write(
        selected.ini_dir().join("GameUserSettings.ini"),
        "[SessionSettings]\nSessionName=Existing world\n",
    )
    .unwrap();
    let engine = Engine::new(import_fixture(), false);
    engine.use_test_settings_target(&root.join("config.json"));
    let selected = engine.preview_install_import(selected).unwrap();
    assert_eq!(selected.session_name, "Existing world");
    let (entered, release) = pause_server_import(&engine, &root);
    let caller = engine.clone();
    let (worker, receipt) = caller.start_install_import(selected).unwrap();
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    drop(caller);
    drop(receipt);
    release.send(()).unwrap();
    worker.join().unwrap();
    let persisted: serde_json::Value = serde_json::from_slice(&fs::read(root.join("config.json")).unwrap()).unwrap();
    let server = persisted["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|server| server["name"] == "Existing")
        .unwrap();
    assert_eq!(server["session_name"], "Existing world");
    assert_import_notice(&root, "Added Existing.");
}

#[test]
fn server_import_wizard_only_publishes_a_saved_server_and_can_retry() {
    let root = TestDir::new("import-wizard-save-fails");
    let selected = Server {
        name: "Existing".into(),
        folder: root.join("Install").to_string_lossy().into_owned(),
        ..Server::default()
    };
    let exe = selected.server_exe();
    fs::create_dir_all(exe.parent().unwrap()).unwrap();
    fs::create_dir_all(selected.ini_dir()).unwrap();
    fs::write(exe, b"test executable").unwrap();
    fs::write(
        selected.ini_dir().join("GameUserSettings.ini"),
        "[SessionSettings]\nSessionName=Existing world\n",
    )
    .unwrap();
    let engine = Engine::new(import_fixture(), false);
    engine.use_test_settings_target(&root.join("config.json"));
    let selected = engine.preview_install_import(selected).unwrap();
    let before = engine.config().servers.len();
    for disabled in [false, true] {
        engine.fail_saves.store(!disabled, Ordering::SeqCst);
        engine.config().no_save = disabled;
        let (worker, receipt) = engine.start_install_import(selected.clone()).unwrap();
        worker.join().unwrap();
        assert!(receipt.try_recv().is_err());
        assert_eq!(engine.config().servers.len(), before);
        assert_eq!(engine.live().len(), before);
    }
    engine.config().no_save = false;
    let (worker, receipt) = engine.start_install_import(selected).unwrap();
    worker.join().unwrap();
    assert_eq!(engine.config().servers.len(), before + 1);
    assert_eq!(engine.live().len(), before + 1);
    let endpoint = receipt
        .recv_timeout(Duration::from_secs(5))
        .expect("the wizard is told which server was added");
    assert!(engine.config().servers.iter().any(|server| server.endpoint == endpoint));
}

fn manager_import_survives_disconnection(arkasm: bool) {
    let root = TestDir::new(if arkasm { "import-host-arkasm" } else { "import-host-asadm" });
    let installs = root.join("installs");
    let folder = installs.join("Island").join("Server Files");
    let imported = Server {
        folder: folder.to_string_lossy().into_owned(),
        ..Server::default()
    };
    fs::create_dir_all(imported.ini_dir()).unwrap();
    fs::write(
        imported.ini_dir().join("GameUserSettings.ini"),
        "[SessionSettings]\nSessionName=From the source\n",
    )
    .unwrap();
    let picked = root.join("MasterSettings.config");
    let request = if arkasm {
        fs::write(installs.join("Island").join("Settings.config"), r#"{"ServerMap":"Ragnarok_WP"}"#).unwrap();
        fs::write(
            &picked,
            serde_json::json!({"AllServersFolder": installs, "ServerFilesFolderName": "Server Files", "MultiShutdownTime": 10}).to_string(),
        )
        .unwrap();
        ManagerImport::ArkAsm {
            path: Some(picked.clone()),
            servers: true,
        }
    } else {
        fs::write(
            root.join("profils.json"),
            serde_json::json!([{"Name": "Island", "ServerPath": folder}]).to_string(),
        )
        .unwrap();
        fs::write(root.join("config.json"), r#"{"Port": 6001}"#).unwrap();
        ManagerImport::AsaDedicatedManager(Some(root.to_path_buf()))
    };
    let legacy = Engine::new(import_fixture(), false);
    let actual = Engine::new(import_fixture(), false);
    let before = actual.config().servers.len();
    let old_path = root.join("legacy").join("config.json");
    let new_path = root.join("host").join("config.json");
    legacy.use_test_settings_target(&old_path);
    actual.use_test_settings_target(&new_path);
    let message = if arkasm {
        legacy.restore_arkasm(&picked, true, false)
    } else {
        legacy.import_asadm(&root)
    }
    .unwrap();
    assert_eq!(actual.preview_manager_import(&request).unwrap().servers, ["Island"]);
    let (entered, release) = pause_server_import(&actual, &root);
    let caller = actual.clone();
    let worker = caller.start_manager_import(request.clone()).unwrap();
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    drop(caller);
    assert_eq!(actual.config().servers.len(), before);
    assert!(actual.import_progress().is_some());
    assert!(actual.file_work_running());
    let busy = actual.start_manager_import(request).unwrap_err();
    assert!(busy.contains("already running"));
    release.send(()).unwrap();
    worker.join().unwrap();
    assert_eq!(actual.import_progress(), None);
    assert!(!actual.file_work_running());
    let read = |path| {
        let mut data: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(data["servers"].as_array().unwrap().len(), before + 1);
        data["servers"][before]["endpoint"] = "allocated-at-import".into();
        data
    };
    assert_eq!(read(new_path), read(old_path));
    assert_import_notice(&root, &message);
}

#[test]
fn an_asadedicatedmanager_import_adds_the_servers_that_are_not_here_yet() {
    let (root, engine) = importable("eng122-asadm", "Files");
    let profiles: Vec<serde_json::Value> = ["Alpha", "Gamma", "Delta", "Gone"]
        .iter()
        .map(|name| serde_json::json!({"Name": format!("{name} server"), "ServerPath": root.join("servers").join(name).join("Files")}))
        .collect();
    let list = root.join("profils.json");
    fs::write(&list, serde_json::Value::from(profiles).to_string()).unwrap();
    let said = engine.import_asadm(&root).unwrap();
    assert!(said.starts_with("ASADedicatedManager's settings were imported, with 1 server added. Check each one before starting it. 1 listed server was left out, as its folder isn't on this PC. Another server already uses console port 27020, so Alpha server gets "), "{said}");
    assert!(
        said.contains(". Not added, as GameUserSettings.ini couldn't be read: Gamma server ("),
        "{said}"
    );
    assert_eq!(named(&engine), ["Delta", "Alpha server"]);
    assert!(
        fs::read_to_string(root.join("app").join("config.json"))
            .unwrap()
            .contains("Alpha server"),
        "saved"
    );
    let said = engine.import_asadm(&root).unwrap();
    assert!(said.starts_with("ASADedicatedManager's app settings were imported, but no servers were added. 1 listed server was left out, as its folder isn't on this PC. Not added"), "{said}");
    fs::remove_dir_all(root.join("servers").join("Gamma")).unwrap();
    let said = engine.import_asadm(&root).unwrap();
    assert!(said.starts_with("ASADedicatedManager's app settings were imported. All 2 of its servers were already here. 2 listed servers were left out, as their folder isn't on this PC."));
    assert!(said.contains("Gamma server") && said.contains("Gone server"), "{said}");
    assert_eq!(named(&engine), ["Delta", "Alpha server"]);
    fs::write(&list, "[]").unwrap();
    let said = engine.import_asadm(&root).unwrap();
    assert_eq!(
        said,
        "ASADedicatedManager's app settings were imported. It lists no servers that are still on this PC, so add them with Import."
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_server_found_a_moment_ago_is_held_only_while_it_is_still_at_that_place() {
    let mut config = Config::default();
    config.servers.extend([
        Server {
            endpoint: "a".into(),
            ..Server::default()
        },
        Server {
            endpoint: "b".into(),
            ..Server::default()
        },
    ]);
    let engine = Engine::new(config, false);
    // "a" was found at 1, then a server before it was removed, so 1 is now "b".
    assert!(
        !engine.hold_listed(&[(1, "a".into())]),
        "the server now at that place isn't the one that was found"
    );
    assert_eq!(engine.state_of(1), Some(State::Stopped));
    assert!(engine.hold_listed(&[(1, "b".into())]));
    assert_eq!(engine.state_of(1), Some(State::Busy));
}

#[test]
fn busy_servers_and_servers_with_later_activity_cannot_be_removed() {
    let mut config = Config::default();
    config.servers.extend([Server::default(), Server::default()]);
    let engine = Engine::new(config, false);
    engine.live()[1].state = State::Running;
    assert!(engine.remove_server(1).is_err());
    assert!(engine.remove_server(0).is_err(), "server 1 would change index while running");
    engine.live()[1].state = State::Stopped;
    lock(&engine.queue).push_back(Queued::Start(1));
    assert!(engine.remove_server(0).is_err());
    engine.cancel_queue();
    assert!(engine.remove_server(0).is_ok());
    assert_eq!(engine.live().len(), 1);
}

#[test]
fn a_blank_map_can_never_wipe_every_world() {
    let server = Server {
        map: "  ".into(),
        folder: "C:/x".into(),
        ..Server::default()
    };
    assert!(!server.safe_map());
    assert!(!Server {
        map: "..".into(),
        ..Server::default()
    }
    .safe_map());
    let mut config = Config::default();
    config.servers.push(server);
    assert!(Engine::new(config, false).wipe_now(0).is_err());
}

#[test]
fn a_wait_of_zero_lasts_until_the_next_start_but_a_failed_start_still_retries() {
    let engine = Engine::new(
        Config {
            auto_start_pause_minutes: 0,
            ..Config::default()
        },
        false,
    );
    assert_eq!(engine.auto_start_pause(), UNTIL_NEXT_START);
    assert_eq!(engine.failed_start_wait(), FAILED_START_WAIT);
    let engine = Engine::new(
        Config {
            auto_start_pause_minutes: 5,
            ..Config::default()
        },
        false,
    );
    assert_eq!(engine.auto_start_pause(), Duration::from_secs(300));
    assert_eq!(engine.failed_start_wait(), Duration::from_secs(300));
}

#[test]
fn updating_all_warns_running_servers_and_queues_stopped_ones() {
    let folder = std::env::temp_dir().join(format!("hub-update-all-{}", std::process::id()));
    let server = Server {
        folder: folder.to_string_lossy().into_owned(),
        ..Server::default()
    };
    fs::create_dir_all(server.program().parent().unwrap()).unwrap();
    fs::write(server.program(), b"x").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server.clone(), server.clone(), Server::default()],
            shared_cache: false,
            ..Config::default()
        },
        false,
    );
    engine.live()[0].state = State::Running;
    assert_eq!(engine.running_to_update(None), 1);
    engine.update_all(None);
    assert_eq!(
        engine.state_of(0),
        Some(State::Running),
        "nothing stops when the update can't happen"
    );
    assert_eq!(engine.queued(), 0);
    engine.config().steamcmd_path = server.program().to_string_lossy().into_owned();
    cache_public_release(&engine, "9");
    engine.update_all(None);
    assert!(within(Duration::from_secs(5), || engine.state_of(0) == Some(State::Stopping)));
    assert_eq!(*lock(&engine.pending_restarts), [0]);
    assert!(matches!(lock(&engine.queue).front(), Some(Queued::Update(1, false))));
    assert_eq!(engine.queued(), 1, "the server that isn't installed is left out");
    engine.update_all(None);
    assert_eq!(engine.queued(), 1, "asking twice doesn't update twice");
    engine.live()[0].cancel.store(true, Ordering::Relaxed);
    let _ = fs::remove_dir_all(folder);
}

#[test]
fn a_worker_that_ends_never_takes_the_line_from_one_started_since() {
    let engine = Engine::new(Config::default(), false);
    let ended = LineWorker(&engine);
    // The worker gave up the line on its way out, and an Update all started another meanwhile.
    lock(&engine.update_line).working = true;
    drop(ended);
    assert!(
        lock(&engine.update_line).working,
        "the new worker keeps the line, so no third starts beside it"
    );
}

#[test]
fn an_update_with_a_running_sibling_verifies_the_steam_depot_and_selection() {
    let (root, _, folder, server, _) = update_fixture("steam-sibling-verification");
    let twin = Server {
        endpoint: "twin".into(),
        ..server.clone()
    };
    let engine = Engine::new(
        Config {
            servers: vec![server.clone(), twin.clone()],
            steamcmd_path: root.join("missing.exe").to_string_lossy().into_owned(),
            no_save: true,
            ..Config::default()
        },
        false,
    );
    *lock(&engine.latest_build) = Some((Instant::now(), Some("5".into())));
    *lock(&engine.steam_app_info) = Some((Instant::now(), TEST_STEAM_APP_INFO.into()));
    engine.live()[0].state = State::Running;
    fs::create_dir_all(folder.join("steamapps")).unwrap();
    let manifest = folder.join("steamapps/appmanifest_2430930.acf");
    for text in [
        TEST_STEAM_MANIFEST.replace("\"55\"", "\"66\""),
        TEST_STEAM_MANIFEST.replace(
            "\"InstalledDepots\"",
            "\"MountedConfig\" { } \"UserConfig\" { \"BetaKey\" \"test\" } \"InstalledDepots\"",
        ),
    ] {
        fs::write(&manifest, text).unwrap();
        engine.live()[1].update_available = true;
        engine.update_blocking(1, &twin, false);
        assert!(engine.live()[1].update_available, "unverified install was called current");
        assert!(console(&engine, 1).iter().any(|line| line.contains("wasn't updated")));
    }
    fs::write(&manifest, TEST_STEAM_MANIFEST).unwrap();
    engine.update_blocking(1, &twin, false);
    assert!(!engine.live()[1].update_available, "verified install is current");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_sibling_after_its_group_update_needs_no_answer_from_steam() {
    let (root, _, folder, server, _) = update_fixture("shared-no-latest");
    fs::remove_dir_all(folder.join("Engine").join("blocked")).unwrap();
    let server = Server {
        endpoint: "first".into(),
        ..server
    };
    let twin = Server {
        name: "Twin".into(),
        endpoint: "twin".into(),
        ..server.clone()
    };
    let config = Config {
        servers: vec![server.clone(), twin.clone()],
        servers_folder: root.to_string_lossy().into_owned(),
        shared_cache: true,
        update_retries: 1,
        steamcmd_path: root.join("missing.exe").to_string_lossy().into_owned(),
        no_save: true,
        ..Config::default()
    };
    let engine = Engine::new(config, false);
    engine.remember_download(&engine.config().update_cache());
    assert!(engine.update_blocking(0, &server, false));
    // Steam gives no answer (no SteamCMD here), but this install was updated a moment ago on this session.
    engine.reserve_start(0, &server).unwrap();
    lock(&engine.toasts).clear();
    assert!(engine.update_blocking(1, &twin, false));
    assert!(
        !lock(&engine.toasts).iter().any(|t| t.contains("wasn't updated")),
        "{:?}",
        lock(&engine.toasts)
    );
    assert!(engine.live()[1].next_update_check.is_none());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_wipe_waits_for_a_reconnected_server_whose_save_folder_is_a_guess() {
    let (root, first) = startable("wipe-guessed");
    let first = Server {
        name: "First".into(),
        endpoint: "first".into(),
        map: "TheIsland_WP".into(),
        ..first
    };
    // Another map as set, but it may have been started with this map's save folder.
    let twin = Server {
        name: "Twin".into(),
        endpoint: "twin".into(),
        map: "ScorchedEarth_WP".into(),
        ..first.clone()
    };
    fs::create_dir_all(first.saves_dir()).unwrap();
    fs::write(first.saves_dir().join("TheIsland_WP.ark"), "world").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![first.clone(), twin.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.live()[1].state = State::Running;
    engine.live()[1].process = Process::open(std::process::id());
    engine.live()[1].run_binds = Some(launch::Effective {
        guessed: true,
        ..launch::effective(&twin)
    });
    let error = engine.wipe_now(0).unwrap_err();
    engine.live()[1].process = None;
    assert!(error.contains("Twin") && error.contains("can't be known"), "{error}");
    assert!(first.saves_dir().join("TheIsland_WP.ark").is_file());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_file_check_turned_down_is_never_called_up_to_date() {
    let (root, _, folder, server, _) = update_fixture("shared-check-refused");
    fs::remove_dir_all(folder.join("Engine").join("blocked")).unwrap();
    let server = Server {
        endpoint: "first".into(),
        ..server
    };
    let twin = Server {
        name: "Twin".into(),
        endpoint: "twin".into(),
        ..server.clone()
    };
    let config = Config {
        servers: vec![server.clone(), twin.clone()],
        servers_folder: root.to_string_lossy().into_owned(),
        shared_cache: true,
        update_retries: 1,
        steamcmd_path: root.join("missing.exe").to_string_lossy().into_owned(),
        no_save: true,
        ..Config::default()
    };
    let engine = Engine::new(config, false);
    engine.remember_download(&engine.config().update_cache());
    assert!(engine.update_blocking(0, &server, false));
    *lock(&engine.latest_build) = Some((Instant::now(), Some("5".into())));
    engine.reserve_start(0, &server).unwrap();
    // The build is current, but a file check asked for checked nothing, so it isn't reported done.
    assert!(engine.update_blocking(1, &twin, true));
    assert!(
        lock(&engine.toasts).iter().any(|t| t.starts_with("Twin: It wasn't updated")),
        "{:?}",
        lock(&engine.toasts)
    );
    assert!(!engine.live()[1].log.iter().any(|line| line.contains("is up to date")));
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn two_update_alls_share_one_worker() {
    let root = TestDir::new("hub-update-one-worker");
    let installed = |name: &str, cluster: &str| {
        let server = Server {
            name: name.into(),
            endpoint: name.into(),
            cluster_id: cluster.into(),
            folder: root.join(name).to_string_lossy().into_owned(),
            rcon_enabled: false,
            ..Server::default()
        };
        fs::create_dir_all(server.program().parent().unwrap()).unwrap();
        fs::write(server.program(), b"x").unwrap();
        server
    };
    let (a, b) = (installed("a", "east"), installed("b", "west"));
    let steamcmd = a.program().to_string_lossy().into_owned();
    let engine = Engine::new(
        Config {
            servers: vec![a, b],
            steamcmd_path: steamcmd,
            shared_cache: false,
            restart_countdown: 5,
            skip_countdown_if_empty: false,
            ..Config::default()
        },
        false,
    );
    // This test's own process stands in for each game; every countdown is called off long before its end.
    for i in 0..2 {
        engine.live()[i].state = State::Running;
        engine.live()[i].process = Process::open(std::process::id());
    }
    cache_public_release(&engine, "9");
    engine.update_all(Some("east"));
    engine.update_all(Some("west"));
    assert!(within(Duration::from_secs(5), || engine.counting_down(0)));
    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        engine.state_of(1),
        Some(State::Running),
        "the second Update all waits for the first one's turn"
    );
    engine.cancel_waiting(0);
    assert!(within(Duration::from_secs(5), || engine.counting_down(1)), "then takes its turn");
    engine.cancel_waiting(1);
    assert!(within(Duration::from_secs(5), || engine.state_of(1) == Some(State::Running)));
    for entry in engine.live().iter_mut() {
        entry.process = None;
    }
}

#[test]
fn a_turn_called_off_once_its_stop_began_still_starts_again() {
    let server = Server {
        endpoint: "a".into(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            ..Config::default()
        },
        false,
    );
    let day = Local::now().date_naive();
    // Its stop began for an Update all turn, then it was taken out of the line before the stop ended.
    lock(&engine.turn_stops).insert("a".into());
    engine.after_stop(0, &server, After::QueueUpdateRestart, day, None);
    assert!(
        matches!(lock(&engine.queue).front(), Some(Queued::StartOnly(0))),
        "it comes back, without the update"
    );
    // Cancel restarts means stay stopped, as it always has.
    lock(&engine.queue).clear();
    lock(&engine.turn_stops).insert("a".into());
    engine.cancel_restarts();
    engine.after_stop(0, &server, After::QueueUpdateRestart, day, None);
    assert!(lock(&engine.queue).is_empty());
}

#[cfg(windows)]
#[test]
fn update_all_takes_one_running_server_down_at_a_time() {
    let root = TestDir::new("hub-update-turns");
    let installed = |name: &str| {
        let server = Server {
            name: name.into(),
            endpoint: name.into(),
            folder: root.join(name).to_string_lossy().into_owned(),
            rcon_enabled: false,
            ..Server::default()
        };
        fs::create_dir_all(server.program().parent().unwrap()).unwrap();
        fs::write(server.program(), b"x").unwrap();
        server
    };
    let (a, b) = (installed("a"), installed("b"));
    // A third profile on a's install goes down with it, as the update replaces the files both run.
    let twin = Server {
        name: "twin".into(),
        endpoint: "twin".into(),
        ..a.clone()
    };
    let steamcmd = a.program().to_string_lossy().into_owned();
    let engine = Engine::new(
        Config {
            servers: vec![a, b, twin],
            steamcmd_path: steamcmd,
            shared_cache: false,
            restart_countdown: 5,
            skip_countdown_if_empty: false,
            ..Config::default()
        },
        false,
    );
    // This test's own process stands in for each game, so a called-off countdown leaves it running.
    // Every countdown here is called off long before it could end, so nothing kills it.
    for i in 0..3 {
        engine.live()[i].state = State::Running;
        engine.live()[i].process = Process::open(std::process::id());
    }
    cache_public_release(&engine, "9");
    engine.live()[2].state = State::Starting;
    engine.update_all(None);
    assert_eq!(
        engine.waiting_for(2),
        Some("restart"),
        "retain a loading sibling in the requested group"
    );
    assert_eq!(engine.state_of(0), Some(State::Running));
    engine.live()[2].state = State::Running;
    assert!(within(Duration::from_secs(5), || engine.counting_down(0) && engine.counting_down(2)));
    thread::sleep(Duration::from_millis(300));
    assert_eq!(engine.state_of(1), Some(State::Running), "b waits for a's turn to end");
    assert_eq!(engine.waiting_for(1), Some("restart"));
    // a's turn ends (here its countdown is called off), and only then does b's countdown begin.
    engine.cancel_waiting(0);
    engine.cancel_waiting(2);
    assert!(within(Duration::from_secs(5), || engine.counting_down(1)), "b's turn came");
    assert_eq!(engine.state_of(0), Some(State::Running));
    engine.cancel_waiting(1);
    assert!(within(Duration::from_secs(5), || engine.state_of(1) == Some(State::Running)));
    for entry in engine.live().iter_mut() {
        entry.process = None;
    }
}

#[test]
fn folders_inside_a_moved_server_follow_it() {
    #[cfg(windows)]
    {
        assert_eq!(
            moved_path("C:/old/backups", "C:/old", "D:/new").unwrap().replace('\\', "/"),
            "D:/new/backups"
        );
        assert_eq!(
            moved_path("c:\\OLD\\Backups\\a", "C:/old/", "D:/new").unwrap().replace('\\', "/"),
            "D:/new/Backups/a"
        );
        assert_eq!(moved_path("C:/elsewhere", "C:/old", "D:/new"), None);
        assert_eq!(moved_path("C:/older", "C:/old", "D:/new"), None);
        assert_eq!(moved_path("", "C:/old", "D:/new"), None);
        assert_eq!(
            moved_path("C:/Old", "C:/old", "D:/new").as_deref(),
            Some("D:/new"),
            "a server sharing the folder"
        );
    }
    #[cfg(target_os = "linux")]
    {
        let root = TestDir::new("hub-moved-path");
        let path = |name| root.join(name).into_os_string().into_string().unwrap();
        let (old, new) = (path("old"), path("new"));
        assert_eq!(moved_path(&path("old/backups"), &old, &new), Some(path("new/backups")));
        assert_eq!(moved_path(&path("old/Backups/a"), &path("old/"), &new), Some(path("new/Backups/a")));
        assert_eq!(moved_path(&path("elsewhere"), &old, &new), None);
        assert_eq!(moved_path(&path("older"), &old, &new), None);
        assert_eq!(moved_path("", &old, &new), None);
        assert_eq!(moved_path(&path("old/."), &old, &new), Some(new), "a server sharing the folder");
    }
}

#[test]
fn a_server_folder_with_locked_ini_files_can_be_deleted() {
    // Deleting an installation must also handle read-only INI files.
    let folder = std::env::temp_dir().join(format!("hub-delete-locked-{}", std::process::id()));
    let file = folder.join("Config").join("Game.ini");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, "[x]").unwrap();
    let mut permissions = fs::metadata(&file).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&file, permissions).unwrap();
    fs::remove_dir_all(&folder).unwrap();
    assert!(!folder.exists());
}

#[test]
fn an_automatic_mod_reset_says_when_folders_were_left() {
    assert_eq!(reset_note(Ok((3, 0)), "Not reset."), None);
    assert!(reset_note(Ok((2, 1)), "Not reset.").is_some_and(|line| line.contains("1 couldn't be deleted")));
    assert_eq!(reset_note(Err("busy".into()), "Not reset.").as_deref(), Some("Not reset. busy"));
}

fn shared(others: &[Server], folder: &str) -> bool {
    shares_files(others, folder).0
}

#[test]
fn deleting_files_spares_what_other_servers_use() {
    let server = |folder: &str, backups: &str| Server {
        folder: folder.into(),
        backup_dir: backups.into(),
        ..Server::default()
    };
    #[cfg(windows)]
    {
        assert!(shared(&[server("C:/Ark/A", "")], "c:\\ark\\a\\"), "same folder");
        assert!(shared(&[server("C:/Ark/A/B", "")], "C:/Ark/A"), "another server inside it");
        assert!(shared(&[server("C:/Ark", "")], "C:/Ark/A"), "inside another server");
        assert!(
            shared(&[server("D:/B", "C:/Ark/A/Backups")], "C:/Ark/A"),
            "another server's backups"
        );
        assert!(!shared(&[server("C:/Ark/AB", "D:/Backups")], "C:/Ark/A"));
    }
    #[cfg(target_os = "linux")]
    {
        let root = TestDir::new("shared-delete");
        let ark = root.join("Ark");
        let a = ark.join("A");
        let a = a.to_str().unwrap();
        let elsewhere = root.join("Elsewhere");
        let elsewhere = elsewhere.to_str().unwrap();
        assert!(shared(&[server(a, "")], &format!("{a}/")), "same folder");
        assert!(shared(&[server(&format!("{a}/B"), "")], a), "another server inside it");
        assert!(shared(&[server(ark.to_str().unwrap(), "")], a), "inside another server");
        assert!(shared(&[server(elsewhere, &format!("{a}/Backups"))], a), "another server's backups");
        assert!(!shared(&[server(&format!("{a}B"), &format!("{elsewhere}/Backups"))], a));
    }
}

#[test]
fn delete_spares_backups_that_land_in_the_folder_through_the_map_name() {
    let other = Server {
        folder: "C:/Other/B".into(),
        backup_dir: "D:/Backups".into(),
        map: "TheIsland_WP".into(),
        ..Server::default()
    };
    // Its backups go to D:\Backups\TheIsland_WP, which is the install being deleted.
    assert!(shared(std::slice::from_ref(&other), "D:/Backups/TheIsland_WP"));
    assert!(!shared(std::slice::from_ref(&other), "D:/Backups/Ragnarok_WP"));
    // And through a junction to it.
    let root = TestDir::new("hub-delete-junction");
    fs::create_dir_all(root.join("real").join("TheIsland_WP").join("ShooterGame")).unwrap();
    if !crate::paths::junction(&root.join("link"), &root.join("real")) {
        eprintln!("skipped: couldn't make a junction");
        return;
    }
    let other = Server {
        backup_dir: root.join("link").to_string_lossy().into_owned(),
        ..other
    };
    assert!(shared(
        std::slice::from_ref(&other),
        &root.join("real").join("TheIsland_WP").to_string_lossy()
    ));
}

#[test]
fn delete_spares_a_junctioned_saves_folder_and_a_launch_cluster_folder() {
    let root = TestDir::new("hub-delete-default");
    let doomed = root.join("doomed");
    fs::create_dir_all(doomed.join("worlds")).unwrap();
    let other = Server {
        folder: root.join("other").to_string_lossy().into_owned(),
        map: "TheIsland_WP".into(),
        ..Server::default()
    };
    // The other server's cluster data, by its launch line alone, is in the folder being deleted.
    let launched = Server {
        extra_args: format!("-clusterID=x -ClusterDirOverride=\"{}\"", doomed.display()),
        ..other.clone()
    };
    assert!(shared(std::slice::from_ref(&launched), &doomed.to_string_lossy()));
    // Its backups go next to its saves, whose folder is a junction into the one being deleted.
    fs::create_dir_all(other.saves_dir().parent().unwrap()).unwrap();
    if !crate::paths::junction(&other.saves_dir(), &doomed.join("worlds")) {
        eprintln!("skipped: couldn't make a junction");
        return;
    }
    assert!(shared(std::slice::from_ref(&other), &doomed.to_string_lossy()));
    fs::remove_dir(other.saves_dir()).unwrap();
}

#[test]
fn delete_spares_a_cluster_folder_junctioned_into_it() {
    let root = TestDir::new("hub-delete-cluster-link");
    let (doomed, base) = (root.join("doomed"), root.join("cluster-base"));
    fs::create_dir_all(doomed.join("transfers")).unwrap();
    fs::create_dir_all(base.join("clusters")).unwrap();
    let other = Server {
        folder: root.join("other").to_string_lossy().into_owned(),
        extra_args: format!("-clusterID=abc -ClusterDirOverride=\"{}\"", base.display()),
        ..Server::default()
    };
    assert!(!shared(std::slice::from_ref(&other), &doomed.to_string_lossy()));
    // Its cluster's own folder leads into the install being deleted.
    if !crate::paths::junction(&base.join("clusters").join("abc"), &doomed.join("transfers")) {
        eprintln!("skipped: couldn't make a junction");
        return;
    }
    assert!(shared(std::slice::from_ref(&other), &doomed.to_string_lossy()));
    fs::remove_dir(base.join("clusters").join("abc")).unwrap();
}

#[test]
fn deleting_files_spares_steamcmd_inside_the_folder() {
    let root = TestDir::new("hub-delete-steamcmd");
    fs::create_dir_all(root.join("ShooterGame")).unwrap();
    fs::create_dir_all(root.join("steamcmd")).unwrap();
    let server = Server {
        name: "doomed".into(),
        folder: root.to_string_lossy().into_owned(),
        ..Server::default()
    };
    let steamcmd_path = root.join("steamcmd").join("steamcmd.exe").to_string_lossy().into_owned();
    let engine = Engine::new(
        Config {
            servers: vec![server],
            steamcmd_path,
            ..Config::default()
        },
        false,
    );
    engine.use_test_settings_target(&root.join("settings").join("config.json"));
    let plan = engine.prepare_install_deletion(&engine.server(0).unwrap()).unwrap();
    assert_eq!(engine.complete_install_deletion(plan, None), Ok(0));
    assert!(engine.server(0).is_none(), "the server itself is removed");
    // Deleting runs on a thread of its own, so give it time to have done so.
    for _ in 0..20 {
        assert!(root.join("steamcmd").is_dir(), "SteamCMD was deleted with the server's files");
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_task_that_panics_still_lets_go_of_the_server() {
    let engine = Engine::new(
        Config {
            servers: vec![Server::default()],
            ..Config::default()
        },
        false,
    );
    engine.run_busy(0, "Panicking", |_| panic!("a test panic"));
    within(Duration::from_secs(5), || engine.state_of(0) != Some(State::Busy));
    assert_eq!(engine.state_of(0), Some(State::Stopped));
    assert!(engine.live()[0].job.is_none());
}

/// An empty program file and a temp folder, with nothing that reaches outside it.
pub(super) fn startable(name: &str) -> (PathBuf, Server) {
    let root = std::env::temp_dir().join(format!("hub-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let server = Server {
        folder: root.to_string_lossy().into_owned(),
        cluster_dir: root.join("cluster").to_string_lossy().into_owned(),
        firewall_rule: false,
        lock_ini: false,
        ..Server::default()
    };
    fs::create_dir_all(server.win64()).unwrap();
    fs::write(server.server_exe(), "").unwrap();
    (root, server)
}

#[test]
fn a_server_whose_join_password_cant_be_written_stays_stopped() {
    let (root, server) = startable("ini-blocked");
    let server = Server {
        server_password: "secret".into(),
        ..server
    };
    // A folder where the settings file goes, so the password can't be written.
    fs::create_dir_all(server.ini_dir().join("GameUserSettings.ini")).unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            ..Config::default()
        },
        false,
    );
    engine.set_state(0, State::Starting);
    let error = engine.launch(0, &server, false).unwrap_err();
    assert!(error.contains("settings"), "it must not get as far as starting: {error}");
    assert!(engine.live()[0].process.is_none());
    fs::remove_dir_all(root).unwrap();
}

/// A port nothing on this PC uses, so a start's port checks never touch a real game port.
/// It's checked on every address, as start does, and let go just before the test uses it. ASA
/// binds only its game port, so the port above it needn't be free.
pub(super) fn spare_port() -> u16 {
    // Taken from below Windows' dynamic range (49152 up), which every socket bound to port 0 draws from,
    // so another test can't be handed the same port the moment this one lets it go; and each port is
    // given out once per run. One that's in use, or reserved, is passed over.
    static NEXT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(41000);
    loop {
        let port = NEXT.fetch_add(2, Ordering::Relaxed);
        assert!(port < 49000, "ran out of spare test ports");
        let free = |p: u16| std::net::UdpSocket::bind(("0.0.0.0", p)).is_ok() && std::net::TcpListener::bind(("0.0.0.0", p)).is_ok();
        if free(port) {
            return port;
        }
    }
}

const TEST_STEAM_APP_INFO: &str =
    r#""2430930" { "depots" { "branches" { "public" { "buildid" "5" } } "2430931" { "manifests" { "public" { "gid" "55" } } } } }"#;
const TEST_STEAM_MANIFEST: &str = "\"AppState\"\n{\n\t\"StateFlags\"\t\t\"4\"\n\t\"buildid\"\t\t\"5\"\n\t\"TargetBuildID\"\t\t\"5\"\n\t\"InstalledDepots\" { \"2430931\" { \"manifest\" \"55\" } }\n}\n";

fn cache_public_release(engine: &Engine, build: &str) {
    let now = Instant::now();
    *lock(&engine.steam_app_info) = Some((now, TEST_STEAM_APP_INFO.replace("\"5\"", &format!("\"{build}\""))));
    *lock(&engine.latest_build) = Some((now, Some(build.into())));
}

/// An installed server and a finished shared download. A folder blocks one file, and no SteamCMD is available.
fn update_fixture(name: &str) -> (PathBuf, PathBuf, PathBuf, Server, Arc<Engine>) {
    let root = std::env::temp_dir().join(format!("hub-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let (cache, folder) = (root.join("UpdateCache"), root.join("server"));
    let records = cache.join("steamapps");
    fs::create_dir_all(&records).unwrap();
    fs::write(records.join("appmanifest_2430930.acf"), TEST_STEAM_MANIFEST).unwrap();
    fs::create_dir_all(cache.join("Engine")).unwrap();
    fs::write(cache.join("Engine").join("game.dll"), "new").unwrap();
    fs::write(cache.join("Engine").join("blocked"), "new").unwrap();
    let server = Server {
        folder: folder.to_string_lossy().into_owned(),
        ..Server::default()
    };
    fs::create_dir_all(server.win64()).unwrap();
    fs::write(server.server_exe(), "").unwrap();
    fs::create_dir_all(folder.join("Engine").join("blocked")).unwrap();
    let config = Config {
        servers: vec![server.clone()],
        servers_folder: root.to_string_lossy().into_owned(),
        shared_cache: true,
        update_retries: 1,
        steamcmd_path: root.join("missing.exe").to_string_lossy().into_owned(),
        no_save: true,
        ..Config::default()
    };
    let engine = Engine::new(config, false);
    engine.remember_download(&engine.config().update_cache());
    *lock(&engine.steam_app_info) = Some((Instant::now(), TEST_STEAM_APP_INFO.into()));
    (root, cache, folder, server, engine)
}

#[test]
fn managed_restart_all_keeps_nine_of_twelve_maps_playable_and_cancellable() {
    let servers = (0..12)
        .map(|index| Server {
            endpoint: format!("rolling-map-{index}"),
            rcon_enabled: false,
            ..Server::default()
        })
        .collect();
    let engine = Engine::new(
        Config {
            servers,
            no_save: true,
            restart_countdown: 5,
            skip_countdown_if_empty: false,
            ..Config::default()
        },
        false,
    );
    engine.start_available.store(128 << 30, Ordering::Relaxed);
    for entry in engine.live().iter_mut() {
        entry.state = State::Running;
        entry.process = Process::open(std::process::id());
    }
    // Even on the same binaries, a plain restart can leave the other maps running.
    engine.restart_all(None, false);
    assert!(within(Duration::from_secs(5), || (0..3).all(|i| engine.counting_down(i))));
    assert_eq!(engine.live().iter().filter(|e| e.state == State::Running).count(), 9);
    assert_eq!(lock(&engine.update_line).waiting.len(), 9);
    engine.give_up_update_line();
    assert_eq!(
        lock(&engine.update_line).waiting.len(),
        9,
        "Steam errors must not erase plain restarts"
    );
    for i in 3..12 {
        engine.cancel_waiting(i);
    }
    for i in 0..3 {
        engine.cancel_countdown(i);
    }
    assert!(within(Duration::from_secs(5), || !lock(&engine.update_line).working));
    assert!(engine.live().iter().all(|e| e.state == State::Running));
    assert!(lock(&engine.pending_restarts).is_empty());
    for entry in engine.live().iter_mut() {
        entry.process = None;
    }
}

#[test]
fn managed_reinstall_of_a_current_build_keeps_its_warning_and_still_restarts() {
    let (root, engine) = update_all_fixture("forced-reinstall", |root| root.join("unused").display().to_string());
    cache_public_release(&engine, "5");
    assert_eq!(engine.up_to_date(0), Some(true));
    engine.config().stop_countdown = false;
    engine.live()[0].process = Process::open(std::process::id());
    engine.queue_rolling_restarts(&[(0, "current".into())], true, Some(5), "maintenance", None);
    assert!(within(Duration::from_secs(5), || engine.counting_down(0)));
    assert!(engine.live()[0].stop_after == Some(After::QueueUpdateRestart));
    engine.cancel_countdown(0);
    assert!(within(Duration::from_secs(5), || !lock(&engine.update_line).working));
    assert_eq!(engine.state_of(0), Some(State::Running));
    engine.live()[0].process = None;
    let _ = fs::remove_dir_all(root);
}

#[test]
fn rolling_updates_require_a_recent_complete_roster_from_the_current_run() {
    let mut entry = Live::default();
    assert!(!entry.has_fresh_roster());
    entry.roster_at = Some(Instant::now() - Duration::from_secs(90));
    assert!(!entry.has_fresh_roster());
    entry.roster_at = Some(Instant::now() - Duration::from_secs(5));
    entry.started = Some(Instant::now());
    assert!(!entry.has_fresh_roster());
    entry.roster_at = Some(Instant::now());
    assert!(entry.has_fresh_roster());
    entry.console_down = true;
    assert!(!entry.has_fresh_roster());
    entry.console_down = false;
    entry.roster_partial = true;
    assert!(!entry.has_fresh_roster());
    entry.roster_partial = false;
    entry.roster_pending = Some((String::new(), 1));
    assert!(!entry.has_fresh_roster());
}

#[test]
fn rolling_updates_verify_the_shared_build_before_taking_players_offline() {
    let (root, cache, folder, server, engine) = update_fixture("rolling-stage");
    let records = folder.join("steamapps");
    fs::create_dir_all(&records).unwrap();
    fs::write(records.join("appmanifest_2430930.acf"), "\"buildid\"\t\t\"4\"\n").unwrap();
    engine.config().servers[0].endpoint = "online".into();
    {
        let mut live = engine.live();
        live[0].state = State::Running;
        live[0].applied_line = launch::arguments(&server);
        live[0].recovery_run = RunFiles::capture(&server, &live[0].applied_line);
        live[0].run_binds = Some(launch::effective(&server));
    }
    assert_eq!(engine.shared_cache().unwrap(), Some(cache.clone()));
    lock(&engine.pending_restarts).push(0);
    let turn = [(0, "online".into(), TurnPlan::Update(5))];
    cache_public_release(&engine, "5");
    assert_eq!(engine.up_to_date(0), Some(false));
    let manifest = records.join("appmanifest_2430930.acf");
    fs::write(
        &manifest,
        r#""AppState" { "UserConfig" { "BetaKey" "beta" } "MountedConfig" { "BetaKey" "public" } }"#,
    )
    .unwrap();
    assert_eq!(engine.prepare_update_turn(&turn), DownloadStage::Retry);
    assert_eq!(engine.state_of(0), Some(State::Running));
    fs::write(&manifest, "\"buildid\"\t\t\"4\"\n").unwrap();
    let claim = engine.cache_claim(&cache).unwrap();
    assert_eq!(engine.prepare_update_turn(&turn), DownloadStage::Busy);
    assert_eq!(*lock(&engine.pending_restarts), [0]);
    assert_eq!(engine.state_of(0), Some(State::Running));
    drop(claim);
    assert_eq!(
        engine.prepare_update_turn(&turn),
        DownloadStage::Ready,
        "the verified cache needs no SteamCMD"
    );
    lock(&engine.pending_restarts).clear();
    cache_public_release(&engine, "6");
    engine.queue_update_line_host(&[(0, "online".into())], 5, None, None);
    assert!(within(Duration::from_secs(5), || !lock(&engine.update_line).working));
    assert!(lock(&engine.pending_restarts).is_empty());
    assert_eq!(engine.state_of(0), Some(State::Running));
    assert!(!engine.counting_down(0));
    assert!(engine.live()[0].next_update_check.is_some(), "preserve Steam failure backoff");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn prepared_start_only_rechecks_a_confirmed_newer_release_for_the_same_claim() {
    let (root, _, folder, server, engine) = update_fixture("prepared-release");
    fs::create_dir_all(folder.join("steamapps")).unwrap();
    fs::write(folder.join("steamapps/appmanifest_2430930.acf"), TEST_STEAM_MANIFEST).unwrap();
    let plan = PlannedStart::new(0, &server.endpoint, None);
    let batch = Arc::new(startup::StartBatch {
        since: Instant::now(),
        total: 1,
        ready: AtomicU32::new(0),
    });
    {
        let mut live = engine.live();
        plan.claim(&mut live[0]);
        live[0].start_batch = Some(BatchMember::queued(&batch));
        BatchMember::claim(&mut live[0], &Queued::StartOnly(0));
        live[0].start_batch.as_mut().unwrap().prepared_build = Some(5);
    }
    cache_public_release(&engine, "5");
    assert!(!engine.newer_prepared_release(&plan, &server));
    cache_public_release(&engine, "6");
    assert!(engine.newer_prepared_release(&plan, &server));
    engine.live()[0].start_retry = None;
    assert!(!engine.newer_prepared_release(&plan, &server));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn startup_prepares_one_cached_update_while_slots_are_full_and_preserves_its_grant() {
    let (root, _, folder, _, engine) = update_fixture("startup-lookahead");
    fs::remove_dir(folder.join("Engine").join("blocked")).unwrap();
    engine.config().servers[0].endpoint = "next".into();
    engine.config().max_parallel_starts = 2;
    engine.start_available.store(128 << 30, Ordering::Relaxed);
    for id in ["first", "second"] {
        let server = Server {
            endpoint: id.into(),
            folder: root.join(id).to_string_lossy().into_owned(),
            ..Server::default()
        };
        fs::create_dir_all(server.win64()).unwrap();
        let line = launch::arguments(&server);
        engine.live().push(Live {
            state: State::Starting,
            started: Some(Instant::now() - Duration::from_secs(15)),
            recovery_run: RunFiles::capture(&server, &line),
            run_binds: Some(launch::effective(&server)),
            applied_line: line,
            ..Live::default()
        });
        engine.config().servers.push(server);
    }
    let (sent, received) = mpsc::channel();
    let ticket = engine.hand_off_restart_waiters(vec![sent]);
    let grant = RestartAuth::new("operator", "test", vec!["restart"], || Ok(()), None);
    engine.register_restart_auth("next", grant.clone());
    lock(&engine.queue).push_back(Queued::UpdateStart(0, ticket));
    engine.pump_queue();
    assert_eq!(
        received.recv_timeout(Duration::from_secs(10)),
        Ok(true),
        "{:?}",
        engine.live()[0].log
    );
    assert!(within(Duration::from_secs(5), || !engine.queue_busy.load(Ordering::Acquire)));
    assert_eq!(fs::read(folder.join("Engine/game.dll")).unwrap(), b"new");
    assert_eq!(engine.state_of(0), Some(State::Stopped));
    assert!(matches!(lock(&engine.queue).front(), Some(Queued::StartOnly(0))));
    assert_eq!(engine.queued(), 1);
    assert!(engine.peek_restart_auth("next").is_some());
    engine.cancel_guarded_start("next", &grant);
    assert_eq!(engine.queued(), 0);
    assert!(engine.peek_restart_auth("next").is_none());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_failed_download_after_a_half_applied_update_is_no_repair() {
    let (root, cache, _, server, engine) = update_fixture("later-download");
    // Nothing to reuse, so it downloads, and with no SteamCMD that fails before touching the server.
    fs::remove_dir_all(cache.join("steamapps")).unwrap();
    engine.live()[0].partly_updated = true;
    engine.update_blocking(0, &server, false);
    assert!(engine.live()[0].partly_updated, "the install is still mixed");
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn an_update_that_wrote_nothing_into_the_install_leaves_it_startable() {
    use std::os::windows::fs::OpenOptionsExt;
    let (root, cache, folder, server, engine) = update_fixture("wrote-nothing");
    // Held with no sharing, so no game file can be copied, as when there's no room for any.
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(cache.join("Engine").join("game.dll"))
        .unwrap();
    assert!(
        engine.update_blocking(0, &server, false),
        "the old install is whole, so it may start"
    );
    assert!(!engine.live()[0].partly_updated);
    assert!(!folder.join("Engine").join("game.dll").exists());
    drop(held);
    fs::remove_dir_all(root).unwrap();
}

/// A stand-in SteamCMD in `root` that "downloads" one game file into its depot folder, for a rollback.
fn fake_steamcmd(root: &Path) -> String {
    let steamcmd = root.join("steamcmd").join("steamcmd.bat");
    fs::create_dir_all(steamcmd.parent().unwrap()).unwrap();
    let depot = r"%~dp0steamapps\content\app_2430930\depot_2430931\ShooterGame";
    fs::write(
        &steamcmd,
        format!("@echo off\r\nmkdir \"{depot}\"\r\necho old> \"{depot}\\file.txt\"\r\necho Depot download complete\r\n"),
    )
    .unwrap();
    steamcmd.to_string_lossy().into_owned()
}

/// Rolls a server back with `fake_steamcmd` and waits for it to finish.
fn rolled_back(engine: &Arc<Engine>, index: usize) {
    engine.rollback(index, "123".into(), false);
    // SteamCMD is shared by every test, and each waits its turn.
    within(Duration::from_secs(300), || engine.state_of(index) == Some(State::Stopped));
    assert_eq!(
        engine.state_of(index),
        Some(State::Stopped),
        "the rollback never ended: {:?}",
        engine.live()[index].log
    );
}

#[cfg(windows)]
#[test]
fn a_rollback_that_works_ends_the_hold_on_a_partly_updated_install() {
    let root = TestDir::new("hub-rollback-clears");
    let folder = root.join("server");
    let server = Server {
        folder: folder.to_string_lossy().into_owned(),
        ..Server::default()
    };
    fs::create_dir_all(server.win64()).unwrap();
    fs::write(server.server_exe(), "").unwrap();
    let config = Config {
        servers: vec![server],
        steamcmd_path: fake_steamcmd(&root),
        update_retries: 1,
        no_save: true,
        ..Config::default()
    };
    let engine = Engine::new(config, false);
    engine.live()[0].partly_updated = true;
    rolled_back(&engine, 0);
    assert!(folder.join("ShooterGame").join("file.txt").is_file(), "the rollback went through");
    assert!(!engine.live()[0].partly_updated);
}

#[test]
fn a_half_applied_update_whose_repair_fails_holds_the_start_back() {
    let (root, _, folder, server, engine) = update_fixture("half-applied");
    assert!(
        !engine.update_blocking(0, &server, false),
        "a queued start must wait for a repair that works"
    );
    assert_eq!(
        fs::read(folder.join("Engine").join("game.dll")).unwrap(),
        b"new",
        "the copy did reach the server"
    );
    assert_eq!(engine.state_of(0), Some(State::Stopped));
    // A start by hand or by crash recovery is held back too, until an update works.
    assert!(engine.start(0, None).unwrap_err().contains("partly"));
    fs::remove_dir_all(folder.join("Engine").join("blocked")).unwrap();
    assert!(engine.update_blocking(0, &server, false));
    assert!(!engine.live()[0].partly_updated);
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn a_rollback_that_failed_partway_holds_every_start_even_after_reopening() {
    let root = TestDir::new("hub-rollback-partway");
    let folder = root.join("server");
    let server = Server {
        folder: folder.to_string_lossy().into_owned(),
        ..Server::default()
    };
    fs::create_dir_all(server.win64()).unwrap();
    fs::write(server.server_exe(), "").unwrap();
    // The older build has two files; a folder sits where one of them goes, so only the other is copied.
    fs::create_dir_all(folder.join("ShooterGame").join("blocked")).unwrap();
    let steamcmd = root.join("steamcmd").join("steamcmd.bat");
    fs::create_dir_all(steamcmd.parent().unwrap()).unwrap();
    let depot = r"%~dp0steamapps\content\app_2430930\depot_2430931\ShooterGame";
    fs::write(&steamcmd, format!("@echo off\r\nmkdir \"{depot}\"\r\necho old> \"{depot}\\file.txt\"\r\necho old> \"{depot}\\blocked\"\r\necho Depot download complete\r\n")).unwrap();
    let config = Config {
        servers: vec![server],
        steamcmd_path: steamcmd.to_string_lossy().into_owned(),
        update_retries: 1,
        no_save: true,
        ..Config::default()
    };
    let engine = Engine::new(config.clone(), false);
    rolled_back(&engine, 0);
    assert!(
        folder.join("ShooterGame").join("file.txt").is_file(),
        "part of the older build went in"
    );
    assert!(engine.live()[0].log.iter().any(|line| line.contains("Rollback failed")));
    assert!(engine.start(0, None).unwrap_err().contains("partly"));
    // Closing and opening the app again forgets nothing.
    let reopened = Engine::new(config.clone(), false);
    assert!(reopened.start(0, None).unwrap_err().contains("partly"));
    // A rollback that goes through ends it.
    fs::remove_dir_all(folder.join("ShooterGame").join("blocked")).unwrap();
    rolled_back(&reopened, 0);
    assert!(!steam::needs_repair(&folder));
}

#[test]
fn a_mark_left_during_the_start_probes_is_seen_once_reserved() {
    let (root, server) = startable("mark-during-start");
    let server = Server {
        port: spare_port(),
        rcon_enabled: false,
        ..server
    };
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    // A spare port can be taken by another test before the start checks it, which is refused before the
    // step checked here; such a clash is tried again on a fresh port rather than failing the test.
    let mut error = String::new();
    for _ in 0..5 {
        tests::MARK_DURING_START.set(true);
        error = engine.start(0, None).unwrap_err();
        tests::MARK_DURING_START.set(false);
        // The port check comes before the mark is made, so a clash leaves no mark to clear.
        if !error.contains("already in use") {
            break;
        }
        engine.config().servers[0].port = spare_port();
    }
    assert!(error.contains("partly"), "{error}");
    assert_eq!(engine.state_of(0), Some(State::Stopped));
    assert!(!engine.live()[0].launching);
    assert!(
        !server.ini_dir().join("GameUserSettings.ini").exists(),
        "nothing was prepared for the start"
    );
    fs::remove_dir_all(root).unwrap();
}

/// An installed server updated straight from Steam, with a stand-in SteamCMD that prints `lines` and fails.
fn direct_update(name: &str, lines: &str) -> (PathBuf, Server, Arc<Engine>) {
    let (root, server) = startable(name);
    let steamcmd = root.join("tools").join("steamcmd.bat");
    fs::create_dir_all(steamcmd.parent().unwrap()).unwrap();
    fs::write(
        &steamcmd,
        format!("@echo off\r\nif \"%~1\"==\"+login\" exit /b 0\r\n{lines}echo Error! App '2430930' state is 0x6 after update job.\r\nexit /b 1\r\n"),
    )
    .unwrap();
    // The game's lists of its own files.
    fs::write(
        root.join("Manifest_NonUFSFiles_Win64.txt"),
        "game.dll\t2026-11-14T20:13:39.875Z\r\nnew.dll\t2026-11-14T20:13:39.875Z\r\n",
    )
    .unwrap();
    fs::write(root.join("Manifest_UFSFiles_Win64.txt"), "").unwrap();
    let config = Config {
        servers: vec![server.clone()],
        steamcmd_path: steamcmd.to_string_lossy().into_owned(),
        update_retries: 1,
        shared_cache: false,
        no_save: true,
        ..Config::default()
    };
    (root, server, Engine::new(config, false))
}

#[cfg(windows)]
#[test]
fn steamcmd_working_in_the_install_marks_it_first() {
    // Failed while still downloading: nothing went into the install, so it starts as it was.
    let (root, server, engine) = direct_update(
        "direct-download",
        "echo  Update state (0x61) downloading, progress: 42.17 (5000 / 12000)\r\n",
    );
    assert!(engine.update_blocking(0, &server, false));
    assert!(!steam::needs_repair(Path::new(&server.folder)));
    fs::remove_dir_all(root).unwrap();
    // Failed while putting files in place: it may hold two builds, now and after reopening.
    let (root, server, engine) = direct_update(
        "direct-commit",
        "echo  Update state (0x101) committing, progress: 10.00 (1 / 10)\r\necho x>\"%~dp0..\\new.dll\"\r\n",
    );
    assert!(!engine.update_blocking(0, &server, false), "a queued start must wait");
    assert!(steam::needs_repair(Path::new(&server.folder)));
    assert!(engine.start(0, None).unwrap_err().contains("partly"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_update_somebody_asks_for_ends_the_wait_for_a_failed_build_once_it_is_in() {
    let (root, _, folder, server, _) = update_fixture("held-build-update");
    let named = |id: &str, folder: &Path| Server {
        name: id.into(),
        endpoint: id.into(),
        folder: folder.to_string_lossy().into_owned(),
        ..server.clone()
    };
    let held = crate::config::HeldBuild {
        first: "first".into(),
        build: "5".into(),
        at: Local::now().timestamp(),
    };
    let ids = ["asked", "twin", "other"];
    let config = Config {
        servers: vec![
            named("asked", &folder),
            named("twin", &folder),
            named("other", &root.join("other")),
            named("first", &root.join("first")),
        ],
        held_builds: ids.map(|id| (id.to_string(), held.clone())).into(),
        servers_folder: root.to_string_lossy().into_owned(),
        shared_cache: true,
        update_retries: 1,
        steamcmd_path: root.join("missing.exe").to_string_lossy().into_owned(),
        no_save: true,
        ..Config::default()
    };
    let engine = Engine::new(config, false);
    let waiting = || {
        let kept: Vec<_> = engine.config().held_builds.keys().cloned().collect();
        assert_eq!(kept.len(), engine.live().iter().filter(|entry| entry.first_wait.is_some()).count());
        kept
    };
    engine.remember_download(&engine.config().update_cache());
    *lock(&engine.steam_app_info) = Some((Instant::now(), TEST_STEAM_APP_INFO.into()));
    let asked = engine.server(0).unwrap();
    assert!(!engine.update_blocking(0, &asked, false), "a file is in the way");
    assert_eq!(waiting(), ["asked", "other", "twin"], "an update that failed ends nothing");
    fs::remove_dir_all(folder.join("Engine").join("blocked")).unwrap();
    assert!(engine.update_blocking(0, &asked, false));
    assert_eq!(steam::installed_build(&folder).as_deref(), Some("5"));
    assert_eq!(waiting(), ["other"]);
    // A run that leaves build 5 there says nothing about build 6.
    for build in ["6", "5"] {
        let failed = crate::config::HeldBuild {
            build: build.into(),
            ..held.clone()
        };
        engine.live()[0].first_wait = Some(FirstWait::of(&failed, Instant::now(), failed.at));
        engine.config().held_builds.insert("asked".into(), failed);
        assert!(engine.update_blocking(0, &asked, false));
        assert_eq!(waiting().contains(&"asked".to_string()), build == "6", "{build} failed");
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_update_on_a_shared_install_still_clears_the_mod_files() {
    let (root, _, folder, server, _) = update_fixture("shared-mod-reset");
    fs::remove_dir_all(folder.join("Engine").join("blocked")).unwrap();
    let server = Server {
        endpoint: "first".into(),
        mods: vec![111],
        auto_managed_mods: true,
        ..server
    };
    let twin = Server {
        name: "Twin".into(),
        endpoint: "twin".into(),
        mods: Vec::new(),
        ..server.clone()
    };
    let config = Config {
        servers: vec![server.clone(), twin],
        servers_folder: root.to_string_lossy().into_owned(),
        shared_cache: true,
        update_retries: 1,
        steamcmd_path: root.join("missing.exe").to_string_lossy().into_owned(),
        redownload_mods_after_update: true,
        no_save: true,
        ..Config::default()
    };
    let engine = Engine::new(config, false);
    engine.remember_download(&engine.config().update_cache());
    assert!(engine.update_blocking(0, &server, false));
    assert_eq!(steam::installed_build(&folder).as_deref(), Some("5"), "a real game update");
    let log = engine.live()[0].log.clone();
    assert!(
        !log.iter().any(|line| line.contains("weren't cleared")),
        "the twin this update holds doesn't stop it: {log:?}"
    );
    assert_eq!(engine.state_of(1), Some(State::Stopped));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_other_servers_on_an_updated_install_just_start() {
    let (root, _, folder, server, _) = update_fixture("shared-settle");
    fs::remove_dir_all(folder.join("Engine").join("blocked")).unwrap();
    let server = Server {
        endpoint: "first".into(),
        ..server
    };
    let twin = Server {
        name: "Twin".into(),
        endpoint: "twin".into(),
        ..server.clone()
    };
    let config = Config {
        servers: vec![server.clone(), twin.clone()],
        servers_folder: root.to_string_lossy().into_owned(),
        shared_cache: true,
        update_retries: 1,
        steamcmd_path: root.join("missing.exe").to_string_lossy().into_owned(),
        no_save: true,
        ..Config::default()
    };
    let engine = Engine::new(config, false);
    engine.remember_download(&engine.config().update_cache());
    // Both were stopped for the update, and each queued its own update and start.
    lock(&engine.queue).push_back(Queued::UpdateStart(1, 0));
    assert!(engine.update_blocking(0, &server, false));
    assert!(
        matches!(lock(&engine.queue).front(), Some(Queued::StartOnly(1))),
        "the twin just starts"
    );
    // One queued too late to be seen still finds the install up to date, while the first starts again.
    *lock(&engine.latest_build) = Some((Instant::now(), Some("5".into())));
    engine.reserve_start(0, &server).unwrap();
    lock(&engine.toasts).clear();
    assert!(engine.update_blocking(1, &twin, false));
    assert!(!engine.live()[1].update_failed);
    assert!(
        !lock(&engine.toasts).iter().any(|t| t.contains("wasn't updated")),
        "no failure is reported"
    );
    assert!(engine.live()[1].next_update_check.is_none(), "and no 3 hour wait");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_update_waits_out_a_sibling_countdown_and_says_why_it_waits() {
    assert!(
        install_wait(Some(15 * 60)) > Duration::from_secs(15 * 60) + GRACEFUL_TIMEOUT,
        "the sibling's countdown is waited out first"
    );
    let (root, first) = startable("hold-reasons");
    let first = Server {
        name: "First".into(),
        endpoint: "first".into(),
        ..first
    };
    let twin = Server {
        name: "Twin".into(),
        endpoint: "twin".into(),
        ..first.clone()
    };
    let engine = Engine::new(
        Config {
            servers: vec![first, twin],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.live()[1].backing_up = true;
    let error = engine.hold_install(0).unwrap_err();
    assert!(error.contains("Wait for Twin's backup") && !error.contains("Stop"), "{error}");
    engine.live()[1].backing_up = false;
    engine.live()[1].state = State::Busy;
    assert!(engine.hold_install(0).unwrap_err().contains("Twin's current task"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_wipe_sees_the_save_folder_a_running_server_was_started_with() {
    let (root, first) = startable("wipe-started-with");
    let first = Server {
        name: "First".into(),
        endpoint: "first".into(),
        map: "TheIsland_WP".into(),
        extra_args: "?AltSaveDirectoryName=Shared".into(),
        ..first
    };
    // Started with the same save folder, then its option was edited while it runs.
    let twin = Server {
        name: "Twin".into(),
        endpoint: "twin".into(),
        extra_args: String::new(),
        ..first.clone()
    };
    fs::create_dir_all(first.saves_dir()).unwrap();
    fs::write(first.saves_dir().join("TheIsland_WP.ark"), "world").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![first.clone(), twin],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.live()[1].state = State::Running;
    engine.live()[1].applied_line = "TheIsland_WP?listen?AltSaveDirectoryName=Shared -log".into();
    let error = engine.wipe_now(0).unwrap_err();
    assert!(error.contains("Twin"), "{error}");
    assert!(first.saves_dir().join("TheIsland_WP.ark").is_file());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_update_over_a_rollback_copies_every_file() {
    let (root, _, folder, server, engine) = update_fixture("update-over-rollback");
    fs::remove_dir_all(folder.join("Engine").join("blocked")).unwrap();
    // The older build's file: the same size as the latest one and dated later, so Smart Copy alone would keep it.
    fs::write(folder.join("Engine").join("game.dll"), "old").unwrap();
    engine.config().servers[0].rollback_manifest = "123".into();
    let server = Server {
        rollback_manifest: "123".into(),
        ..server
    };
    assert!(engine.update_blocking(0, &server, false));
    assert_eq!(fs::read(folder.join("Engine").join("game.dll")).unwrap(), b"new");
    assert!(engine.config().servers[0].rollback_manifest.is_empty());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_half_applied_update_is_still_held_after_reopening() {
    let (root, _, folder, server, engine) = update_fixture("half-applied-reopen");
    assert!(!engine.update_blocking(0, &server, false));
    let reopened = Engine::new(engine.config().clone(), false);
    assert!(!reopened.live()[0].partly_updated, "the flag alone is forgotten");
    assert!(reopened.start(0, None).unwrap_err().contains("partly"));
    fs::remove_dir_all(folder.join("Engine").join("blocked")).unwrap();
    reopened.remember_download(&reopened.config().update_cache());
    assert!(reopened.update_blocking(0, &server, false));
    assert!(!steam::needs_repair(&folder));
    fs::remove_dir_all(root).unwrap();
}

/// A server's console without the times, with how much was copied and how long it took left out.
fn console(engine: &Engine, index: usize) -> Vec<String> {
    let text = |line: &str| line.split_once("] ").map_or(line, |(_, text)| text).to_string();
    let copied = |line: String| if line.starts_with("Copied ") { "Copied".to_string() } else { line };
    engine.live()[index].log.iter().map(|line| copied(text(line))).collect()
}

fn notices_of(engine: &Engine) -> Vec<(crate::notices::Tone, String)> {
    lock(&engine.notices).list().iter().map(|n| (n.tone, n.text.clone())).collect()
}

/// `update_fixture` with every file of it free to copy, as a server named Island, set by `set`. `lines` are what
/// SteamCMD does, which keeps what it was asked in asked.txt beside the server.
fn update_run(name: &str, lines: &str, set: impl FnOnce(&mut Config)) -> (PathBuf, PathBuf, Server, Arc<Engine>) {
    let (root, cache, folder, server, _) = update_fixture(name);
    fs::remove_dir_all(folder.join("Engine").join("blocked")).unwrap();
    let server = Server {
        name: "Island".into(),
        endpoint: "island".into(),
        ..server
    };
    let steamcmd = root.join("tools").join("steamcmd.bat");
    fs::create_dir_all(steamcmd.parent().unwrap()).unwrap();
    fs::write(steamcmd.with_file_name("appinfo.vdf"), TEST_STEAM_APP_INFO).unwrap();
    fs::copy(
        cache.join("steamapps/appmanifest_2430930.acf"),
        steamcmd.with_file_name("manifest.acf"),
    )
    .unwrap();
    let write_direct_manifest = if lines == STEAM_OK {
        "if /i not \"%~nx2\"==\"UpdateCache\" (mkdir \"%~2\\steamapps\" 2>nul & copy /y \"%~dp0manifest.acf\" \"%~2\\steamapps\\appmanifest_2430930.acf\" >nul)\r\n"
    } else {
        ""
    };
    fs::write(
        &steamcmd,
        format!("@echo off\r\nif \"%~1\"==\"+login\" (type \"%~dp0appinfo.vdf\" & exit /b 0)\r\necho %*>>\"{}\"\r\n{write_direct_manifest}{lines}", root.join("asked.txt").display()),
    )
    .unwrap();
    let mut config = Config {
        servers: vec![server],
        servers_folder: root.to_string_lossy().into_owned(),
        shared_cache: true,
        update_retries: 1,
        steamcmd_path: steamcmd.to_string_lossy().into_owned(),
        no_save: true,
        ..Config::default()
    };
    set(&mut config);
    let server = config.servers[0].clone();
    let engine = Engine::new(config, false);
    engine.remember_download(&engine.config().update_cache());
    *lock(&engine.latest_build) = Some((Instant::now(), Some("5".into())));
    *lock(&engine.steam_app_info) = Some((Instant::now(), TEST_STEAM_APP_INFO.into()));
    (root, cache, server, engine)
}

const STEAM_OK: &str = "echo Success! App '2430930' fully installed.\r\n";
const STEAM_FAILED: &str = "echo Error! App '2430930' state is 0x6 after update job.\r\nexit /b 1\r\n";

/// The arguments the stand-in SteamCMD received on each run.
fn steam_asked(root: &Path) -> Vec<Vec<String>> {
    fs::read_to_string(root.join("asked.txt"))
        .unwrap_or_default()
        .lines()
        .map(|line| {
            crate::launch::split_args(line)
                .into_iter()
                .map(|arg| arg.trim_matches('"').to_string())
                .collect()
        })
        .collect()
}

#[cfg(windows)]
fn steam_update_request(target: &str, validate: bool) -> Vec<&str> {
    let mut args = vec!["+force_install_dir", target, "+login", "anonymous", "+app_update", "2430930"];
    args.extend(validate.then_some("validate"));
    args.push("+quit");
    args
}

#[test]
fn the_shared_steam_copy_preserves_pending_or_unreadable_branch_records() {
    let (root, _, server, engine) = update_run("steam-cache-branch-pending", STEAM_FAILED, |_| {});
    let folder = Path::new(&server.folder);
    fs::create_dir_all(folder.join("steamapps")).unwrap();
    let manifest = folder.join("steamapps/appmanifest_2430930.acf");
    let pending = TEST_STEAM_MANIFEST.replace(
        "\"InstalledDepots\"",
        "\"MountedConfig\" { } \"UserConfig\" { \"BetaKey\" \"test\" } \"InstalledDepots\"",
    );
    for record in [pending.as_bytes(), &[0xff]] {
        fs::write(&manifest, record).unwrap();
        assert!(engine.update_blocking(0, &server, false), "untouched server stays startable");
        assert_eq!(fs::read(&manifest).unwrap(), record);
        assert!(engine.live()[0].update_failed);
        assert!(!folder.join("Engine/game.dll").exists());
        assert!(steam_asked(&root).is_empty());
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_offline_shared_steam_copy_uses_the_download_verified_after_old_app_info() {
    let (root, _, server, engine) = update_run("steam-old-app-info", STEAM_FAILED, |config| {
        config.steamcmd_path = Path::new(&config.servers[0].folder)
            .join("missing.exe")
            .to_string_lossy()
            .into_owned();
    });
    let old = Instant::now() - Duration::from_secs(61);
    *lock(&engine.steam_app_info) = Some((old, TEST_STEAM_APP_INFO.replace("\"55\"", "\"44\"")));
    *lock(&engine.latest_build) = Some((old, Some("4".into())));
    assert!(engine.update_blocking(0, &server, false));
    assert!(!engine.live()[0].update_failed, "{:?}", console(&engine, 0));
    assert_eq!(fs::read(Path::new(&server.folder).join("Engine/game.dll")).unwrap(), b"new");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_update_from_the_shared_download_says_and_leaves_this() {
    use crate::notices::Tone;
    for installing in [false, true] {
        let (root, _, server, engine) = update_run(&format!("eng222-copy-{installing}"), STEAM_FAILED, |_| {});
        if installing {
            fs::remove_dir_all(&server.folder).unwrap();
        }
        {
            let mut live = engine.live();
            (live[0].update_available, live[0].update_failed, live[0].partly_updated) = (true, true, true);
        }
        assert!(engine.update_blocking(0, &server, false));
        let done = if installing {
            "Island is installed and ready to start"
        } else {
            "Island is up to date"
        };
        assert_eq!(
            console(&engine, 0),
            [
                "Using the shared download, so nothing is fetched from Steam",
                "Copying the update into the server folder",
                "Copied",
                done
            ]
        );
        assert!(steam_asked(&root).is_empty());
        let told = if installing {
            "Installed and ready to start"
        } else {
            "Updated to the latest version"
        };
        assert_eq!(notices_of(&engine), [(Tone::Good, told.to_string())]);
        assert!(lock(&engine.toasts).iter().any(|t| t.text == done));
        {
            let live = engine.live();
            assert_eq!((live[0].state, live[0].job.is_none()), (State::Stopped, true));
            assert_eq!(
                (
                    live[0].update_available,
                    live[0].update_failed,
                    live[0].partly_updated,
                    live[0].next_update_check
                ),
                (false, false, false, None)
            );
        }
        assert_eq!(
            lock(&engine.updated_installs)
                .get(&folder_key(&server.folder))
                .map(|(_, release)| release.build.as_str()),
            Some("5")
        );
        assert!(!steam::needs_repair(Path::new(&server.folder)));
        assert_eq!(fs::read(Path::new(&server.folder).join("Engine").join("game.dll")).unwrap(), b"new");
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(windows)]
#[test]
fn an_update_that_fails_says_and_leaves_this() {
    use crate::notices::Tone;
    for (installing, shared) in [(false, false), (true, false), (false, true)] {
        let (root, cache, server, engine) = update_run(&format!("eng222-fails-{installing}-{shared}"), STEAM_FAILED, |config| {
            config.shared_cache = shared;
            config.servers[0].rollback_manifest = "123".into();
        });
        if installing {
            fs::remove_dir_all(&server.folder).unwrap();
        }
        // Nothing the shared download holds can be used.
        let _ = fs::remove_dir_all(cache.join("steamapps"));
        engine.live()[0].update_available = true;
        lock(&engine.queue).push_back(Queued::Update(1, false));
        assert!(engine.update_blocking(0, &server, false), "the old install is whole");
        let why = format!(
            "{} failed: Error! App '2430930' state is 0x6 after update job.",
            if installing { "Install" } else { "Update" }
        );
        assert_eq!(
            console(&engine, 0),
            [
                "Error! App '2430930' state is 0x6 after update job.",
                "SteamCMD attempt 1 of 1 failed",
                &why
            ]
        );
        let mut told = vec![(Tone::Bad, why)];
        told.extend(shared.then(|| {
            (
                Tone::Bad,
                "The download failed, so the updates waiting behind it were cancelled".to_string(),
            )
        }));
        assert_eq!(notices_of(&engine), told);
        let target = if shared {
            cache.display().to_string()
        } else {
            server.folder.clone()
        };
        assert_eq!(steam_asked(&root), [steam_update_request(&target, false)]);
        {
            let live = engine.live();
            assert_eq!((live[0].state, live[0].job.is_none()), (State::Stopped, true));
            assert_eq!(
                (live[0].update_available, live[0].update_failed, live[0].partly_updated),
                (true, true, false)
            );
            let wait = live[0].next_update_check.unwrap().saturating_duration_since(Instant::now());
            assert!(
                wait <= FAILED_UPDATE_WAIT && wait > FAILED_UPDATE_WAIT - Duration::from_secs(60),
                "{wait:?}"
            );
        }
        assert_eq!(
            lock(&engine.queue).len(),
            usize::from(!shared),
            "only a failed shared download drops the updates behind it"
        );
        assert!(lock(&engine.updated_installs).is_empty());
        assert_eq!(engine.config().servers[0].rollback_manifest, "123", "still rolled back");
        assert!(!steam::needs_repair(Path::new(&server.folder)));
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(windows)]
#[test]
fn an_update_that_is_cancelled_is_no_failure_and_calls_nothing_else_off() {
    for (installing, shared) in [(false, false), (true, false), (false, true)] {
        let (root, cache, server, engine) = update_run(
            &format!("eng222-cancel-{installing}-{shared}"),
            "echo at work\r\nping -n 60 127.0.0.1 >nul\r\n",
            |config| config.shared_cache = shared,
        );
        if installing {
            fs::remove_dir_all(&server.folder).unwrap();
        }
        let _ = fs::remove_dir_all(cache.join("steamapps"));
        lock(&engine.queue).push_back(Queued::Update(1, false));
        lock(&engine.update_line).waiting.push_back((1, "b".into(), TurnPlan::Update(5)));
        let (worker, job) = (engine.clone(), server.clone());
        let updating = thread::spawn(move || worker.update_blocking(0, &job, false));
        assert!(within(Duration::from_secs(30), || noted(&engine, "at work") == 1));
        engine.cancel_job(0);
        assert!(!updating.join().unwrap(), "nothing starts after it");
        let verb = if installing { "Install" } else { "Update" };
        assert_eq!(console(&engine, 0), ["at work".to_string(), format!("{verb} cancelled")]);
        assert!(notices_of(&engine).is_empty() && bad_toasts(&engine) == 0);
        assert!(lock(&engine.toasts).iter().any(|t| t.text == format!("{verb} cancelled")));
        assert_eq!((lock(&engine.queue).len(), lock(&engine.update_line).waiting.len()), (1, 1));
        let live = engine.live();
        assert_eq!(
            (
                live[0].state,
                live[0].job.is_none(),
                live[0].update_failed,
                live[0].next_update_check
            ),
            (State::Stopped, true, true, None)
        );
        drop(live);
        // SteamCMD's window can outlive its program a moment.
        let _ = fs::remove_dir_all(root);
    }
}

#[test]
fn a_foreground_update_joins_a_completed_public_download_without_asking_steam_again() {
    let (root, cache, server, engine) = update_run("eng-join-cache", STEAM_FAILED, |_| {});
    engine.cache_busy.store(true, Ordering::Release);
    let (worker, job) = (engine.clone(), server.clone());
    let updating = thread::spawn(move || worker.update_blocking(0, &job, false));
    let waiting = within(Duration::from_secs(10), || {
        engine.live()[0]
            .job
            .as_ref()
            .is_some_and(|job| job.phase == "Waiting for the shared download")
    });
    engine.remember_download(&cache);
    engine.cache_busy.store(false, Ordering::Release);
    assert!(waiting && updating.join().unwrap());
    assert!(!engine.fetch_cancel.load(Ordering::Relaxed));
    assert!(steam_asked(&root).is_empty());
    assert!(steam::download_complete(Path::new(&server.folder)));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_update_cancelled_as_it_waits_for_the_shared_download_fetches_nothing() {
    let (root, cache, server, engine) = update_run("eng222-cancel-wait", STEAM_OK, |_| {});
    fs::remove_dir_all(cache.join("steamapps")).unwrap();
    engine.cache_busy.store(true, Ordering::Release);
    let (worker, job) = (engine.clone(), server.clone());
    let updating = thread::spawn(move || worker.update_blocking(0, &job, false));
    assert!(
        within(Duration::from_secs(20), || engine.live()[0]
            .job
            .as_ref()
            .is_some_and(|job| job.phase == "Waiting for the shared download")),
        "the foreground job waits for the shared download"
    );
    assert!(!engine.fetch_cancel.load(Ordering::Relaxed));
    engine.cancel_job(0);
    assert!(!updating.join().unwrap());
    engine.cache_busy.store(false, Ordering::Release);
    assert_eq!(console(&engine, 0), ["Update cancelled"]);
    assert!(steam_asked(&root).is_empty() || !cache.join("steamapps").exists());
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn an_update_that_cannot_have_the_shared_download_goes_to_steam_itself() {
    let (root, cache, server, engine) = update_run("eng222-claimed", STEAM_OK, |_| {});
    let claim = FileClaim::take(&[&cache]).unwrap();
    assert!(engine.update_blocking(0, &server, false));
    drop(claim);
    let said = console(&engine, 0);
    assert!(said[0].starts_with("Not using the shared download: "), "{said:?}");
    assert_eq!(said[1..], ["Success! App '2430930' fully installed.", "Island is up to date"]);
    assert_eq!(steam_asked(&root), [steam_update_request(&server.folder, false)]);
    assert!(
        !steam::needs_repair(Path::new(&server.folder)),
        "SteamCMD's own mark goes once it worked"
    );
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn a_fetched_download_must_be_whole_and_a_file_check_always_fetches() {
    // SteamCMD says it finished, but its record isn't there.
    let (root, cache, server, engine) = update_run("eng222-not-whole", STEAM_OK, |_| {});
    fs::remove_dir_all(cache.join("steamapps")).unwrap();
    *lock(&engine.cache_downloaded) = None;
    lock(&engine.queue).push_back(Queued::UpdateStart(1, 0));
    assert!(engine.update_blocking(0, &server, false));
    assert_eq!(
        console(&engine, 0),
        [
            "Success! App '2430930' fully installed.",
            "Update failed: the download from Steam didn't finish"
        ]
    );
    assert!(lock(&engine.cache_downloaded).is_none());
    assert!(matches!(lock(&engine.queue).front(), Some(Queued::StartOnly(1))));
    fs::remove_dir_all(root).unwrap();
    // Whole, and only fetched again for a file check that was asked for, an install with a repair mark, or neither.
    for (asked, marked) in [(true, false), (false, true), (false, false)] {
        let (root, cache, server, engine) = update_run(&format!("eng222-fetched-{asked}-{marked}"), STEAM_OK, |_| {});
        let install = Path::new(&server.folder);
        if marked {
            steam::mark_repair(install).unwrap();
        }
        if !asked {
            // Steam has a newer build than the download holds.
            *lock(&engine.latest_build) = Some((Instant::now(), Some("6".into())));
        }
        *lock(&engine.cache_downloaded) = None;
        lock(&engine.downloads_failed).push(Instant::now());
        assert!(engine.update_blocking(0, &server, asked));
        assert_eq!(
            steam_asked(&root),
            [steam_update_request(&cache.to_string_lossy(), asked || marked)]
        );
        assert_eq!(
            console(&engine, 0),
            [
                "Success! App '2430930' fully installed.",
                "Copying the update into the server folder",
                "Copied",
                "Island is up to date"
            ]
        );
        assert!(lock(&engine.cache_downloaded).is_some());
        assert_eq!(
            engine.cache_checked(Some(&cache)),
            asked || marked,
            "a file check counts for the download it checked"
        );
        assert!(
            lock(&engine.downloads_failed).is_empty(),
            "what is said of its failures starts over"
        );
        assert!(!steam::needs_repair(install));
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(windows)]
#[test]
fn files_that_cannot_be_copied_are_put_right_by_steam_in_the_install() {
    for works in [true, false] {
        let (root, _, server, engine) = update_run(
            &format!("eng222-repair-{works}"),
            if works { STEAM_OK } else { STEAM_FAILED },
            |_| {},
        );
        fs::create_dir_all(Path::new(&server.folder).join("Engine").join("blocked")).unwrap();
        assert_eq!(engine.update_blocking(0, &server, false), works);
        let mut said = vec![
            "Using the shared download, so nothing is fetched from Steam",
            "Copying the update into the server folder",
            "Copied",
            "1 files could not be copied, checking the server files",
        ];
        said.extend(if works {
            &["Success! App '2430930' fully installed.", "Island is up to date"][..]
        } else {
            &[
                "Error! App '2430930' state is 0x6 after update job.",
                "SteamCMD attempt 1 of 1 failed",
                "Update failed: Error! App '2430930' state is 0x6 after update job.",
            ]
        });
        assert_eq!(console(&engine, 0), said);
        assert_eq!(steam_asked(&root), [steam_update_request(&server.folder, true)]);
        assert_eq!(steam::needs_repair(Path::new(&server.folder)), !works);
        let live = engine.live();
        assert_eq!((live[0].partly_updated, live[0].update_failed), (!works, !works));
        drop(live);
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn an_update_ends_the_rollback_of_every_profile_on_the_install_and_saves_that() {
    let (root, _, server, engine) = update_run("eng222-rollbacks", STEAM_FAILED, |config| {
        config.no_save = false;
        config.servers[0].rollback_manifest = "123".into();
        let folder = config.servers[0].folder.clone();
        config.servers.push(Server {
            name: "Twin".into(),
            endpoint: "twin".into(),
            folder,
            rollback_manifest: "123".into(),
            ..Server::default()
        });
        config.servers.push(Server {
            name: "Other".into(),
            endpoint: "other".into(),
            folder: format!("{}-other", config.servers[0].folder),
            rollback_manifest: "123".into(),
            ..Server::default()
        });
    });
    let saved = root.join("app").join("config.json");
    engine.use_test_settings_target(&saved);
    assert!(engine.update_blocking(0, &server, false));
    let left: Vec<String> = engine.config().servers.iter().map(|s| s.rollback_manifest.clone()).collect();
    assert_eq!(left, ["", "", "123"]);
    assert_eq!(
        fs::read_to_string(&saved).unwrap().matches("\"123\"").count(),
        1,
        "and the rest saved"
    );
    fs::remove_dir_all(root).unwrap();
    // None to end, so nothing is saved.
    let (root, _, server, engine) = update_run("eng222-no-rollbacks", STEAM_FAILED, |config| config.no_save = false);
    engine.use_test_settings_target(&root.join("app").join("config.json"));
    assert!(engine.update_blocking(0, &server, false));
    assert!(!root.join("app").join("config.json").exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn only_a_new_build_clears_the_mods_the_game_fetches() {
    for (wanted, updated) in [(true, true), (true, false), (false, true)] {
        let (root, cache, server, engine) = update_run(&format!("eng222-mods-{wanted}-{updated}"), STEAM_FAILED, |config| {
            config.redownload_mods_after_update = wanted;
            config.servers[0].mods = vec![7];
            config.servers[0].auto_managed_mods = true;
        });
        if !updated {
            // It has the latest build already.
            let records = Path::new(&server.folder).join("steamapps");
            fs::create_dir_all(&records).unwrap();
            fs::copy(
                cache.join("steamapps").join("appmanifest_2430930.acf"),
                records.join("appmanifest_2430930.acf"),
            )
            .unwrap();
        }
        let folder = server.mods_dir().join("7_mod");
        fs::create_dir_all(&folder).unwrap();
        assert!(engine.update_blocking(0, &server, false));
        assert_eq!(folder.exists(), !(wanted && updated), "{:?}", engine.live()[0].log);
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(windows)]
#[test]
fn a_shared_download_that_keeps_failing_its_check_starts_again() {
    let checking = "echo  Update state (0x5) verifying install, progress: 42.17 (5000 / 12000)\r\n";
    let (root, cache, server, engine) = update_run("eng222-cache-reset", &format!("{checking}{STEAM_FAILED}"), |_| {});
    fs::remove_dir_all(cache.join("steamapps")).unwrap();
    // Left from some earlier download, which each fetch forgets.
    engine.cache_reached.store(true, Ordering::Relaxed);
    for _ in 0..2 {
        assert!(cache.join("Engine").join("game.dll").is_file());
        assert!(engine.update_blocking(0, &server, false));
    }
    assert_eq!(
        noted(&engine, "The update cache keeps failing, so the next update starts it again"),
        1,
        "{:?}",
        engine.live()[0].log
    );
    assert!(!cache.exists() && lock(&engine.cache_downloaded).is_none());
    fs::remove_dir_all(root).unwrap();
    // One whose SteamCMD never got to its files says nothing against them.
    let (root, cache, server, engine) = update_run("eng222-cache-kept", &format!("{NO_LOGIN}{STEAM_FAILED}"), |_| {});
    fs::remove_dir_all(cache.join("steamapps")).unwrap();
    for _ in 0..3 {
        engine.cache_reached.store(true, Ordering::Relaxed);
        assert!(engine.update_blocking(0, &server, false));
    }
    assert!(cache.join("Engine").join("game.dll").is_file());
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn an_update_backs_up_the_saves_before_it_touches_anything() {
    let (root, engine) = with_worlds("eng222-backup", &["a"]);
    let server = engine.server(0).unwrap();
    assert!(engine.update_blocking(0, &server, false));
    assert_eq!(archives(&engine, 0), 1);
    let said = console(&engine, 0);
    let at = |words: &str| {
        said.iter()
            .position(|line| line.contains(words))
            .unwrap_or_else(|| panic!("{words}: {said:?}"))
    };
    assert!(at("Backup") < at("Checking for available updates"), "{said:?}");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn always_check_reaches_the_shared_download_and_smart_copy() {
    assert_eq!(
        update_checks(false, true, true, false),
        (true, true, false),
        "an unchecked shared download goes to Steam"
    );
    assert_eq!(
        update_checks(false, true, true, true),
        (true, false, false),
        "a checked one is reused, every file copied"
    );
    assert_eq!(update_checks(false, false, true, false), (false, false, true));
    assert_eq!(
        update_checks(true, false, true, true),
        (true, true, false),
        "a file check asked for always goes to Steam"
    );
    let (root, cache, folder, server, engine) = update_fixture("always-check");
    fs::remove_dir_all(folder.join("Engine").join("blocked")).unwrap();
    // Damaged, the same size as the good file and newer, which Smart Copy alone would leave.
    fs::write(folder.join("Engine").join("game.dll"), "bad").unwrap();
    engine.config().always_validate = true;
    // Not checked this session, so it isn't reused: SteamCMD is asked, and here there is none.
    assert!(engine.update_blocking(0, &server, false));
    assert!(!engine.live()[0].log.iter().any(|line| line.contains("Using the shared download")));
    assert_eq!(fs::read(folder.join("Engine").join("game.dll")).unwrap(), b"bad");
    engine.note_cache_checked(&cache, true);
    assert!(engine.update_blocking(0, &server, false));
    assert_eq!(
        fs::read(folder.join("Engine").join("game.dll")).unwrap(),
        b"new",
        "every file is copied"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn reuse_is_decided_after_waiting_for_the_shared_download() {
    let (root, cache, folder, server, engine) = update_fixture("checked-after-wait");
    fs::remove_dir_all(folder.join("Engine").join("blocked")).unwrap();
    engine.config().always_validate = true;
    engine.note_cache_checked(&cache, true);
    // A check of the shared download is under way as the update begins, and fails.
    engine.cache_busy.store(true, Ordering::Release);
    let updating = {
        let (engine, server) = (engine.clone(), server.clone());
        thread::spawn(move || engine.update_blocking(0, &server, false))
    };
    assert!(within(Duration::from_secs(5), || engine
        .state_of(0)
        .is_some_and(State::is_steam_job)));
    thread::sleep(Duration::from_millis(300));
    engine.note_cache_checked(&cache, false);
    engine.cache_busy.store(false, Ordering::Release);
    updating.join().unwrap();
    assert!(
        !engine.live()[0].log.iter().any(|line| line.contains("Using the shared download")),
        "the failed check counts"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_check_counts_only_for_the_download_and_build_it_checked() {
    let (root, cache, _, _, engine) = update_fixture("checked-which");
    engine.note_cache_checked(&cache, true);
    assert!(engine.cache_checked(Some(&cache)));
    // Another servers folder picks another download.
    assert!(!engine.cache_checked(Some(&root.join("OtherCache"))));
    // A new build came down without a check.
    let record = cache.join("steamapps").join("appmanifest_2430930.acf");
    fs::write(&record, fs::read_to_string(&record).unwrap().replace("\"5\"", "\"6\"")).unwrap();
    assert!(!engine.cache_checked(Some(&cache)));
    // A check that failed takes back what an earlier one found.
    engine.note_cache_checked(&cache, true);
    engine.note_cache_checked(&cache, false);
    assert!(!engine.cache_checked(Some(&cache)));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_start_asked_for_by_id_never_starts_the_server_that_took_its_place() {
    let named = |id: &str| Server {
        name: id.into(),
        endpoint: id.into(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![named("a"), named("b"), named("c")],
            ..Config::default()
        },
        false,
    );
    // The web page, Discord or auto-start picked b, then a was removed before the start began.
    engine.remove_server(0).unwrap();
    assert!(engine.start_updated(1, Some("b")).unwrap_err().contains("list changed"));
    assert_eq!(engine.state_of(1), Some(State::Stopped), "c was not started");
}

/// A server whose join password couldn't be read, beside one with nothing missing.
fn held_fixture() -> Arc<Engine> {
    let held = Server {
        name: "Held".into(),
        endpoint: "held".into(),
        folder: "C:/hub-held".into(),
        auto_start: true,
        auto_update: true,
        rcon_enabled: false,
        missing_secrets: vec![crate::config::JOIN_PASSWORD.into()],
        ..Server::default()
    };
    let fine = Server {
        name: "Fine".into(),
        endpoint: "fine".into(),
        folder: "C:/hub-fine".into(),
        ..Server::default()
    };
    Engine::new(
        Config {
            servers: vec![held, fine],
            no_save: true,
            ..Config::default()
        },
        false,
    )
}

#[test]
fn every_start_of_a_server_with_a_lost_password_is_refused_and_no_other() {
    let engine = held_fixture();
    let refused = |why: Result<(), String>| assert!(why.unwrap_err().contains("join password"));
    refused(engine.start(0, None));
    refused(engine.start_updated(0, Some("held")));
    engine.live()[0].update_available = true;
    refused(engine.start_updated(0, Some("held")));
    assert!(lock(&engine.queue).is_empty(), "not behind an update either");
    engine.queued_start(0, Some("held".into()), Some(false));
    let notices: Vec<String> = lock(&engine.notices)
        .list()
        .iter()
        .filter(|n| n.server == "Held")
        .map(|n| n.text.clone())
        .collect();
    assert!(
        notices.len() == 1 && notices[0].contains("join password"),
        "said once, without retries: {notices:?}"
    );
    assert!(
        !engine.start(1, None).unwrap_err().contains("password"),
        "the other is only not installed"
    );
    // Set, or given up, it is like any other.
    engine.config().servers[0].server_password = "new".into();
    assert!(!engine.start(0, None).unwrap_err().contains("password"));
    engine.config().servers[0].server_password.clear();
    refused(engine.start(0, None));
    engine.config().servers[0].missing_secrets.clear();
    assert!(!engine.start(0, None).unwrap_err().contains("password"));
}

#[test]
fn a_running_server_with_a_lost_password_is_not_stopped_to_come_back() {
    let engine = held_fixture();
    for index in 0..2 {
        engine.live()[index].state = State::Running;
    }
    for after in [
        After::Restart,
        After::UpdateRestart,
        After::QueueRestart,
        After::QueueUpdateRestart,
        After::ApiUpdateRestart,
        After::Scheduled,
        After::Timed,
        After::Memory,
    ] {
        assert!(!engine.stop_if(0, 5, "", after, |_| true));
        assert_eq!(engine.state_of(0), Some(State::Running), "it couldn't be started again");
    }
    let told = lock(&engine.notices).list().iter().filter(|n| n.server == "Held").count();
    assert_eq!(told, 1, "said once");
    engine.stop_all(None, 5, "", After::Restart);
    assert_eq!(
        (engine.state_of(0), engine.state_of(1)),
        (Some(State::Running), Some(State::Stopping))
    );
    assert_eq!(*lock(&engine.pending_restarts), [1], "nothing waits for it to stop");
    assert!(
        engine.stop_if(0, 5, "", After::Nothing, |_| true),
        "stopping it for good is still possible"
    );
    for index in 0..2 {
        engine.live()[index].cancel.store(true, Ordering::Relaxed);
    }
}

#[test]
fn a_countdown_asked_for_in_the_pop_up_runs_whatever_the_saved_choice_is() {
    for minutes in [5, 0] {
        let named = |id: &str| Server {
            name: id.into(),
            endpoint: id.into(),
            ..Server::default()
        };
        let engine = Engine::new(
            Config {
                servers: vec![named("a"), named("b")],
                stop_countdown: minutes == 0,
                no_save: true,
                ..Config::default()
            },
            false,
        );
        engine.live().iter_mut().for_each(|entry| entry.state = State::Running);
        engine.stop_all(None, minutes, "", After::Nothing);
        let counting: Vec<bool> = engine.live().iter().map(|entry| entry.in_countdown).collect();
        assert_eq!(counting, [minutes > 0; 2], "asked for {minutes} minutes");
        engine
            .live()
            .iter_mut()
            .for_each(|entry| entry.cancel.store(true, Ordering::Relaxed));
    }
}

#[cfg(windows)]
#[test]
fn a_game_that_cannot_be_asked_to_save_is_not_said_to_be() {
    for n in 0..4 {
        let root = std::env::temp_dir().join(format!("hub-unasked-backup-{n}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let server = Server {
            endpoint: "a".into(),
            folder: root.join("server").to_string_lossy().into_owned(),
            backup_dir: root.join("backups").to_string_lossy().into_owned(),
            map: "TheIsland_WP".into(),
            rcon_enabled: n != 0,
            rcon_password: "pw".into(),
            rcon_port: 1,
            ..Server::default()
        };
        fs::create_dir_all(server.saves_dir()).unwrap();
        fs::write(server.saves_dir().join("TheIsland_WP.ark"), "world").unwrap();
        let engine = Engine::new(
            Config {
                servers: vec![server.clone()],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        fixture_run(&engine, &server, State::Running);
        {
            let mut live = engine.live();
            live[0].applied_line = "TheIsland_WP?listen".into();
            match n {
                1 => {
                    live[0].run_binds = Some(launch::Effective {
                        guessed: true,
                        ..launch::effective(&server)
                    })
                }
                2 => live[0].run_password = None,
                _ => {}
            }
        }
        if n == 1 {
            live_files(&engine, &server);
        }
        engine.backup_now(0, true);
        let said: Vec<String> = lock(&engine.toasts).iter().map(|toast| toast.text.clone()).collect();
        assert_eq!(said.iter().any(|text| text.contains("asked to save")), n == 3, "case {n}: {said:?}");
        if n == 3 {
            // Nothing listens, so this one would wait out the save.
            engine.live()[0].state = State::Stopped;
        }
        assert!(within(Duration::from_secs(20), || !engine.live()[0].backing_up));
        engine.live()[0].process = None;
        let _ = fs::remove_dir_all(root);
    }
}

/// The files of a run whose launch was read, as a run with guessed ports may still have.
#[cfg(windows)]
fn live_files(engine: &Engine, server: &Server) {
    engine.live()[0].recovery_run = RunFiles::capture(server, "TheIsland_WP?listen");
}

#[test]
fn countdowns_that_would_be_silent_get_chat_and_it_is_said_once() {
    let mut config = Config {
        countdown_chat: false,
        countdown_broadcast: false,
        no_save: true,
        ..Config::default()
    };
    assert!(config.voice_countdowns() && config.countdown_chat && !config.countdown_broadcast);
    assert!(!config.voice_countdowns(), "once");
    let engine = Engine::new(config, false);
    let told = |engine: &Engine| {
        lock(&engine.notices)
            .list()
            .iter()
            .filter(|notice| notice.text.contains("Server chat is on now"))
            .count()
    };
    assert_eq!((told(&engine), engine.config().countdowns_were_silent), (1, false));
    // Choices of their own stay: no countdown, quiet on an empty server, broadcast alone.
    let mut kept = Config {
        countdown_chat: false,
        countdown_broadcast: true,
        stop_countdown: false,
        skip_messages_if_empty: true,
        no_save: true,
        ..Config::default()
    };
    assert!(!kept.voice_countdowns());
    assert_eq!(
        (
            kept.countdown_chat,
            kept.countdown_broadcast,
            kept.stop_countdown,
            kept.skip_messages_if_empty
        ),
        (false, true, false, true)
    );
    assert_eq!(told(&Engine::new(kept, false)), 0);
}

#[test]
fn a_merged_list_keeps_what_only_the_target_has() {
    let root = TestDir::new("hub-list-merge");
    let server = |id: &str| Server {
        name: id.into(),
        endpoint: id.into(),
        folder: root.join(id).to_string_lossy().into_owned(),
        ..Server::default()
    };
    let (a, b) = (server("a"), server("b"));
    let engine = Engine::new(
        Config {
            servers: vec![a.clone(), b.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let id = |digit: &str| digit.repeat(32);
    for (server, digits) in [(&a, ["1", "2"]), (&b, ["2", "3"])] {
        fs::create_dir_all(server.ban_list().parent().unwrap()).unwrap();
        fs::write(server.ban_list(), digits.map(|d| format!("{0},{0},0\r\n", id(d))).concat()).unwrap();
    }
    let wait = |wanted: &[String]| {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let found = banlist::read(&b.ban_list()).unwrap_or_default();
            if found == wanted || Instant::now() > deadline {
                return found;
            }
            thread::sleep(Duration::from_millis(20));
        }
    };
    let merged = [id("2"), id("3"), id("1")];
    engine.copy_player_lists(a.clone(), vec![b.clone()], Server::ban_list, "ban list".into(), false);
    assert_eq!(wait(&merged), merged, "a ban only b had is kept");
    let replaced = [id("1"), id("2")];
    engine.copy_player_lists(a.clone(), vec![b.clone()], Server::ban_list, "ban list".into(), true);
    assert_eq!(wait(&replaced), replaced);
    // A file in an encoding that would lose letters is left as it is, with nothing merged into it.
    let odd = [b"# caf\xE9\r\n".as_slice(), id("9").as_bytes()].concat();
    assert!(banlist::merged(&odd, id("1").as_bytes()).is_err());
    assert!(
        banlist::merged(id("1").as_bytes(), id("1").as_bytes()).unwrap().is_none(),
        "nothing to add"
    );
}

#[test]
fn a_start_whose_server_moved_in_the_list_never_takes_over_another() {
    let named = |id: &str| Server {
        name: id.into(),
        endpoint: id.into(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![named("a"), named("b"), named("c")],
            ..Config::default()
        },
        false,
    );
    // Start picks b, then a is removed during its checks, so c now sits where b was.
    let picked = engine.server(1).unwrap();
    engine.remove_server(0).unwrap();
    assert!(engine.reserve_start(1, &picked).is_err());
    assert_eq!(engine.state_of(1), Some(State::Stopped), "c was not taken over");
    assert_eq!(engine.state_of(0), Some(State::Stopped));
    assert_eq!(
        engine.reserve_start(0, &picked),
        Ok(()),
        "b itself can still be started where it is now"
    );
}

#[test]
fn a_new_start_does_not_inherit_the_old_runs_waiting_restart_or_interval() {
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                endpoint: "a".into(),
                ..Server::default()
            }],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let server = engine.server(0).unwrap();
    let since = Instant::now();
    {
        let mut live = engine.live();
        let entry = &mut live[0];
        // The last run stopped between ticks while still waiting for its turn.
        entry.restart_wanted = Some(since);
        entry.scheduled_restart_due = Some(Local::now());
        entry.restart_blocked = true;
        entry.respawn_next_start = true;
        entry.timed_since = Some(since);
        entry.timed_due = Some((since, 2));
    }
    engine.reserve_start(0, &server).unwrap();
    {
        let mut live = engine.live();
        let entry = &mut live[0];
        assert!(entry.restart_wanted.is_none() && entry.scheduled_restart_due.is_none() && !entry.restart_blocked);
        assert!(entry.timed_since.is_none() && entry.timed_due.is_none() && !entry.respawn_next_start);
        // In contrast, an actual scheduled stop has consumed its request and can ask for
        // the respawn on the next launch.
        entry.state = State::Stopped;
        entry.respawn_next_start = true;
    }
    engine.reserve_start(0, &server).unwrap();
    assert!(engine.live()[0].respawn_next_start);
}

#[test]
fn a_twin_moved_into_the_old_place_gets_nothing_planned_for_the_stopped_server() {
    let shared = |id: &str| Server {
        name: id.into(),
        endpoint: id.into(),
        folder: "C:\\Ark\\Shared".into(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![shared("x"), shared("a"), shared("b")],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    // a stopped for an update; x was removed during the wait, so its twin b now sits where a was.
    let stopped = engine.server(1).unwrap();
    engine.remove_server(0).unwrap();
    assert!(!engine.same_server(1, &stopped), "one folder, but another server");
    engine.after_stop(1, &stopped, After::Update, Local::now().date_naive(), None);
    let queue = lock(&engine.queue);
    assert!(
        queue.iter().all(|queued| queued.index() == 0) && queue.len() == 1,
        "only a, found again by its id, waits to update"
    );
}

#[test]
fn a_new_run_that_already_ended_gets_nothing_planned_for_the_old_one() {
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                endpoint: "a".into(),
                ..Server::default()
            }],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let server = engine.server(0).unwrap();
    let stopped_run = engine.live()[0].run_generation;
    // Started again during the wait, and already gone again: no process is left to tell by.
    engine.reserve_start(0, &server).unwrap();
    engine.set_state(0, State::Stopped);
    assert!(engine.live()[0].process.is_none());
    engine.after_stop(0, &server, After::Update, Local::now().date_naive(), Some(stopped_run));
    assert_eq!(engine.queued(), 0);
    let this_run = engine.live()[0].run_generation;
    engine.after_stop(0, &server, After::Update, Local::now().date_naive(), Some(this_run));
    assert_eq!(engine.queued(), 1, "the run that stopped still gets its follow-up");
}

#[test]
fn a_start_that_panics_never_leaves_the_server_launching() {
    let (root, server) = startable("launch-panics");
    let server = Server {
        endpoint: "a".into(),
        port: spare_port(),
        rcon_enabled: false,
        ..server
    };
    let engine = Engine::new(
        Config {
            servers: vec![server],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    PANIC_IN_LAUNCH.set(true);
    let result = engine.start(0, None);
    PANIC_IN_LAUNCH.set(false);
    assert_eq!(result, Err("The start stopped unexpectedly".to_string()));
    let live = engine.live();
    assert!(!live[0].launching, "its log would never be read again");
    assert_eq!(live[0].state, State::Stopped, "it can be started again");
    drop(live);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_new_run_is_seen_in_the_hold_that_queues_or_reserves() {
    let today = NaiveDate::from_ymd_opt(2026, 11, 4).unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                endpoint: "a".into(),
                next_wipe: Some("2026-11-04".into()),
                ..Server::default()
            }],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let stopped_run = engine.live()[0].run_generation;
    // Started and stopped again after after_stop's first look.
    engine.live()[0].run_generation += 1;
    assert!(!engine.queue_as(0, "a", Some(stopped_run), |queue, _| queue.push_back(Queued::Restart(0))));
    assert_eq!(engine.queued(), 0);
    assert!(!engine.hold_run(0, "a", Some(stopped_run)));
    engine.wipe_if_due(0, today, "a", Some(stopped_run));
    assert_eq!(
        engine.server(0).unwrap().next_wipe.as_deref(),
        Some("2026-11-04"),
        "the later run was not wiped"
    );
    assert_eq!(engine.state_of(0), Some(State::Stopped));
    let this_run = engine.live()[0].run_generation;
    assert!(engine.hold_run(0, "a", Some(this_run)), "its own run is still held");
}

#[test]
fn the_direct_restart_after_a_stop_checks_the_run_too() {
    let (root, server) = startable("direct-restart");
    let server = Server {
        endpoint: "a".into(),
        port: spare_port(),
        rcon_enabled: false,
        ..server
    };
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let stopped_run = engine.live()[0].run_generation;
    // A newer run that has already ended.
    engine.reserve_start(0, &server).unwrap();
    engine.set_state(0, State::Stopped);
    assert_eq!(
        engine.start_outcome_of(0, Some("a"), Some(stopped_run), None).unwrap_err(),
        STARTED_SINCE
    );
    assert_eq!(engine.state_of(0), Some(State::Stopped), "not started again by the old stop");
    let this_run = engine.live()[0].run_generation;
    assert_eq!(
        engine.reserve_start_of(0, &server, Some(this_run), None),
        Ok(()),
        "its own run's restart still goes ahead"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn follow_ups_check_the_id_as_they_act() {
    let today = NaiveDate::from_ymd_opt(2026, 11, 4).unwrap();
    let server = |id: &str| Server {
        endpoint: id.into(),
        next_wipe: Some("2026-11-04".into()),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![server("b")],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    // a's follow-up, with b now in its place.
    assert!(!engine.queue_as(0, "a", None, |queue, _| queue.push_back(Queued::Restart(0))));
    assert_eq!(engine.queued(), 0, "nothing queued for b");
    engine.wipe_if_due(0, today, "a", None);
    assert_eq!(
        engine.server(0).unwrap().next_wipe.as_deref(),
        Some("2026-11-04"),
        "b was not wiped or moved on"
    );
    assert_eq!(engine.state_of(0), Some(State::Stopped));
    assert!(engine.queue_as(0, "b", None, |queue, _| queue.push_back(Queued::Restart(0))));
    assert_eq!(engine.queued(), 1);
}

#[test]
fn servers_on_consecutive_game_ports_can_both_start() {
    // An ASA server binds only its own game port, so a cluster on 27509, 27510 and so on runs side by side,
    // and a game port (UDP) may be another server's console port (TCP).
    let (root_a, a) = startable("consecutive-a");
    let (root_b, b) = startable("consecutive-b");
    let (root_c, c) = startable("consecutive-c");
    let (root_d, d) = startable("consecutive-d");
    // Each keeps its cluster data in its own folder, not the temp folder other tests' servers share.
    let own = |s: Server, id: &str, port, rcon_port| Server {
        endpoint: id.into(),
        port,
        rcon_port,
        cluster_dir: format!("{}\\cluster", s.folder),
        ..s
    };
    let (a, b, c, d) = (
        own(a, "a", 27509, 27519),
        own(b, "b", 27510, 27520),
        own(c, "c", 27519, 27530),
        own(d, "d", 27510, 27540),
    );
    let engine = Engine::new(
        Config {
            servers: vec![a.clone(), b.clone(), c.clone(), d.clone()],
            one_start_at_a_time: false, // Exercise simultaneous port reservations.
            no_save: true,
            ..Config::default()
        },
        false,
    );
    assert_eq!(engine.reserve_start(0, &a), Ok(()));
    let busy = engine.running_ports();
    assert!(
        busy.contains(&(false, 27509)) && busy.contains(&(true, 27519)) && !busy.contains(&(false, 27510)),
        "{busy:?}"
    );
    assert_eq!(engine.reserve_start(1, &b), Ok(()), "the game port above a running one");
    assert_eq!(
        engine.reserve_start(2, &c),
        Ok(()),
        "a game port on a running server's console port"
    );
    assert!(engine.reserve_start(3, &d).is_err(), "the same game port as a running server");
    for root in [root_a, root_b, root_c, root_d] {
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(windows)]
#[test]
fn api_bypass_is_one_launch_and_never_moves_a_dll() {
    let (root, server) = startable("direct-api");
    let server = Server {
        endpoint: "bypass".into(),
        use_server_api: true,
        port: spare_port(),
        rcon_enabled: false,
        ..server
    };
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let dll = server.win64().join("version.dll");
    fs::write(&dll, "untouched").unwrap();
    assert!(engine
        .run_without_api(0, &server, 0, None, false)
        .unwrap_err()
        .contains("Version.dll"));
    assert_eq!(fs::read_to_string(&dll).unwrap(), "untouched");
    fs::remove_file(dll).unwrap();
    assert!(engine.run_without_api(0, &server, 1, None, false).is_err());
    assert!(engine.run_without_api(0, &server, 0, None, true).is_err());
    RUN_INSTEAD.set([Some(r"C:\Windows\System32\hostname.exe"), None]);
    engine.run_without_api(0, &server, 0, None, false).unwrap();
    assert!(engine.server(0).unwrap().use_server_api);
    assert_eq!(engine.server(0).unwrap().program(), server.win64().join("AsaApiLoader.exe"));
    assert_eq!(engine.live()[0].api_mode, ApiMode::Bypassed);
    assert!(!engine.live()[0].on_loader);
    assert_eq!(launch::launch_record_contents(&server).unwrap().2, ApiMode::Bypassed);
    let _ = fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn a_cancelled_start_with_the_loader_keeps_its_record() {
    // Any harmless program stands in for the loader and the game; it is ended as soon as it is made.
    for loader in [true, false] {
        let (root, server) = startable(&format!("one-shot-cancel-{loader}"));
        let server = Server {
            endpoint: "a".into(),
            clear_item_traits: true,
            use_server_api: loader,
            cluster_dir: format!("{}\\cluster", server.folder),
            ..server
        };
        RUN_INSTEAD.set([Some(r"C:\Windows\System32\hostname.exe"), None]);
        let engine = Engine::new(
            Config {
                servers: vec![server.clone()],
                ..Config::default()
            },
            false,
        );
        engine.use_test_settings_target(&root.join("config.json"));
        engine.set_state(0, State::Starting);
        engine.live()[0].cancel.store(true, Ordering::Relaxed);
        assert_eq!(engine.launch(0, &server, false), Ok(()));
        assert_eq!(engine.state_of(0), Some(State::Stopped), "cancelled");
        assert!(engine.server(0).unwrap().clear_item_traits);
        assert_eq!(
            engine.config().one_shot_runs.contains_key("a"),
            loader,
            "a loader may have started its game before it was ended"
        );
        let _ = fs::remove_dir_all(root);
    }
}

#[test]
fn a_launch_that_fails_keeps_the_one_time_switches_on() {
    let (root, server) = startable("one-shot-launch");
    let server = Server {
        endpoint: "a".into(),
        clear_item_traits: true,
        port: spare_port(),
        rcon_port: spare_port(),
        cluster_dir: format!("{}\\cluster", server.folder),
        ..server
    };
    let engine = Engine::new(
        Config {
            servers: vec![server],
            ..Config::default()
        },
        false,
    );
    let file = root.join("config.json");
    engine.use_test_settings_target(&file);
    // The program is empty, so Windows refuses to run it.
    let error = engine.start(0, None).unwrap_err();
    assert!(error.contains("Could not start the server"), "{error}");
    assert!(
        fs::read_to_string(file.with_extension("bak"))
            .unwrap()
            .contains("-ForceClearItemTraits"),
        "what it would pass was kept before the launch"
    );
    assert!(engine.config().one_shot_runs.is_empty(), "nothing ran");
    let saved: serde_json::Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    assert!(
        saved.get("one_shot_runs").is_none() && saved["servers"][0]["clear_item_traits"] == true,
        "and reopening the app still has it on for the real start"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_start_on_the_apps_own_port_is_refused() {
    let (root, server) = startable("console-on-app-port");
    let (web, dynamic) = (spare_port(), spare_port());
    let server = Server {
        endpoint: "a".into(),
        port: spare_port(),
        rcon_port: dynamic,
        cluster_dir: format!("{}\\cluster", server.folder),
        ..server
    };
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            web_port: web,
            dynamic_port: dynamic,
            web_enabled: true,
            web_password: "x".into(),
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let error = engine.start(0, None).unwrap_err();
    assert!(error.contains("live settings"), "{error}");
    engine.config().servers[0].rcon_port = web;
    let error = engine.start(0, None).unwrap_err();
    assert!(error.contains("web page"), "{error}");
    assert_eq!(engine.state_of(0), Some(State::Stopped), "nothing was started");
    assert!(
        !server.ini_dir().join("GameUserSettings.ini").exists(),
        "it never got as far as preparing the start"
    );
    // With the web page off nothing listens on its port, so the start goes ahead (to the empty program here).
    engine.config().web_enabled = false;
    let error = engine.start(0, None).unwrap_err();
    assert!(!error.contains("web page") && !error.contains("in use"), "{error}");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn starts_on_shared_ini_files_fail_closed_even_with_distinct_ports() {
    let (root, owner) = startable("owned-folder");
    let owner = Server {
        name: "Owner".into(),
        endpoint: "owner".into(),
        ..owner
    };
    // Two maps from one install, with ports of their own. The same folder is written another way.
    let twin = Server {
        name: "Twin".into(),
        endpoint: "twin".into(),
        folder: format!("{}{}", owner.folder, std::path::MAIN_SEPARATOR),
        port: spare_port(),
        rcon_enabled: false,
        ..owner.clone()
    };
    let fresh = Server {
        name: "Fresh".into(),
        endpoint: "fresh".into(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![owner.clone(), twin, fresh],
            ..Config::default()
        },
        false,
    );
    // Browse and a typed or pasted path both commit through set_folder, which refuses another server's folder.
    assert!(engine
        .set_folder("fresh", format!("{}/.", owner.folder), None)
        .unwrap_err()
        .contains("Owner"));
    assert!(engine.server(2).unwrap().folder.is_empty());
    let own = root.join("fresh").to_string_lossy().into_owned();
    assert_eq!(engine.set_folder("fresh", own.clone(), None), Ok(()));
    assert_eq!(engine.server(2).unwrap().folder, own);
    // Identical physical installs must serialize. The first start hasn't opened sockets yet.
    let twin = engine.server(1).unwrap();
    let ini = owner.ini_dir().join("GameUserSettings.ini");
    fs::create_dir_all(ini.parent().unwrap()).unwrap();
    fs::write(&ini, b"unchanged").unwrap();
    engine.reserve_start(0, &owner).unwrap();
    assert!(engine.reserve_start(1, &twin).unwrap_err().contains("same server settings files"));
    assert_eq!(fs::read(ini).unwrap(), b"unchanged");
    engine.live()[0].state = State::Stopped;
    assert_eq!(engine.reserve_start(1, &twin), Ok(()));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn preparing_install_deletion_neither_removes_the_profile_nor_targets_its_new_path() {
    let root = TestDir::new("hub-prepare-delete");
    let source = root.join("install");
    fs::create_dir_all(source.join("ShooterGame")).unwrap();
    let server = Server {
        endpoint: "original".into(),
        folder: source.to_string_lossy().into_owned(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            ..Config::default()
        },
        false,
    );
    let prepared = engine.prepare_install_deletion(&server).unwrap();
    assert_eq!(engine.state_of(0), Some(State::Stopped), "preparing does not change profile state");
    drop(prepared);
    let prepared = engine.prepare_install_deletion(&server).unwrap();
    engine.config().servers[0].folder = root.join("different").to_string_lossy().into_owned();
    assert!(engine.complete_install_deletion(prepared, None).is_err());
    assert_eq!(
        engine.state_of(0),
        Some(State::Stopped),
        "a stale claim does not hold or remove the profile"
    );
    assert!(source.is_dir());
}

#[test]
fn install_deletion_refuses_a_replacement_directory_after_preparation() {
    let root = TestDir::new("hub-delete-replacement");
    let source = root.join("install");
    let old = root.join("old");
    fs::create_dir_all(source.join("ShooterGame")).unwrap();
    let server = Server {
        endpoint: "original".into(),
        folder: source.to_string_lossy().into_owned(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            ..Config::default()
        },
        false,
    );
    engine.use_test_settings_target(&root.join("settings").join("config.json"));
    let prepared = engine.prepare_install_deletion(&server).unwrap();
    fs::rename(&source, &old).unwrap();
    fs::create_dir_all(source.join("ShooterGame")).unwrap();
    fs::write(source.join("unrelated"), "keep").unwrap();
    assert_eq!(engine.complete_install_deletion(prepared, None).unwrap(), 0);
    assert!(within(Duration::from_secs(5), || lock(&engine.toasts)
        .iter()
        .any(|toast| toast.contains("identity changed"))));
    assert_eq!(fs::read(source.join("unrelated")).unwrap(), b"keep");
    assert!(old.join("ShooterGame").is_dir());
}

#[cfg(target_os = "linux")]
#[test]
fn linux_deletes_an_install_only_while_no_process_uses_it() {
    use std::process::Command;
    let root = TestDir::new("hub-delete-linux");
    let source = root.join("install");
    let saves = source.join("ShooterGame").join("Saved");
    fs::create_dir_all(&saves).unwrap();
    fs::write(saves.join("world.ark"), "world").unwrap();
    let outside = root.join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("kept"), "kept").unwrap();
    std::os::unix::fs::symlink(&outside, source.join("ShooterGame").join("link")).unwrap();
    let server = Server {
        endpoint: "original".into(),
        folder: source.to_string_lossy().into_owned(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            ..Config::default()
        },
        false,
    );
    engine.use_test_settings_target(&root.join("settings").join("config.json"));
    let refused = |user: u32, how: &str| {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let error = engine.prepare_install_deletion(&server).err().unwrap_or_default();
            if (error.contains(&format!("process {user} ")) && error.contains(how)) || Instant::now() > deadline {
                return error;
            }
            thread::sleep(Duration::from_millis(20));
        }
    };
    // A program the Hub didn't start, working in the install.
    let mut worker = Command::new("sleep").arg("30").current_dir(&saves).spawn().unwrap();
    let error = refused(worker.id(), "works in the install");
    assert!(error.contains("works in the install"), "{error}");
    let _ = worker.kill();
    worker.wait().unwrap();
    // One holding a save open from elsewhere.
    let mut holder = Command::new("sh")
        .args(["-c", "exec 3<\"$0\"; exec sleep 30"])
        .arg(saves.join("world.ark"))
        .spawn()
        .unwrap();
    let error = refused(holder.id(), "open");
    assert!(error.contains("has a file of the install open"), "{error}");
    let _ = holder.kill();
    holder.wait().unwrap();
    // Prepared while idle, then something starts working in it: checked again before deleting.
    let plan = engine.prepare_install_deletion(&server).unwrap();
    let mut late = Command::new("sleep").arg("30").current_dir(&saves).spawn().unwrap();
    let (told, finished) = mpsc::channel();
    assert_eq!(engine.complete_install_deletion(plan, Some(told)), Ok(0));
    assert!(finished.recv_timeout(Duration::from_secs(10)).unwrap().is_err());
    assert!(lock(&engine.toasts).iter().any(|toast| toast.contains("kept because process")));
    assert!(saves.join("world.ark").is_file(), "nothing was deleted");
    let _ = late.kill();
    late.wait().unwrap();
    // With nothing using it, it goes, and the link goes without what it points to. The kept files'
    // profile was removed, so it is added back as a new session would have it.
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            ..Config::default()
        },
        false,
    );
    engine.use_test_settings_target(&root.join("settings").join("config.json"));
    let plan = engine.prepare_install_deletion(&server).unwrap();
    let (told, finished) = mpsc::channel();
    assert_eq!(engine.complete_install_deletion(plan, Some(told)), Ok(0));
    assert_eq!(finished.recv_timeout(Duration::from_secs(10)), Ok(Ok(())));
    assert!(!source.exists());
    assert_eq!(fs::read_to_string(outside.join("kept")).unwrap(), "kept");
}

/// Two profiles on one fixture install, each with a loader (a shell)
/// that has started its own copy of the game, as AsaApiLoader hands over to the game.
#[cfg(target_os = "linux")]
fn loaders_on_one_install(tag: &str) -> (TestDir, Arc<Engine>, [std::process::Child; 2]) {
    let root = TestDir::new(tag);
    let server = |endpoint: &str| Server {
        endpoint: endpoint.into(),
        folder: root.join("install").to_string_lossy().into_owned(),
        ..Server::default()
    };
    let (a, b) = (server("a"), server("b"));
    let exe = a.server_exe();
    fs::create_dir_all(exe.parent().unwrap()).unwrap();
    fs::copy("/usr/bin/python3", &exe).unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![a, b],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let loaders = [0, 1].map(|_| process::fixture_loader(&exe));
    within(Duration::from_secs(5), || process::running_ids(&exe).len() == 2);
    for (index, loader) in loaders.iter().enumerate() {
        let mut live = engine.live();
        live[index].state = State::Running;
        live[index].run_generation = 1;
        live[index].on_loader = true;
        live[index].process = Process::open(loader.id());
    }
    (root, engine, loaders)
}

#[cfg(target_os = "linux")]
fn game_of(engine: &Engine, index: usize) -> Option<Process> {
    let server = engine.server(index).unwrap();
    let ids = loader_ids(&engine.live(), index);
    ids.and_then(|ids| game_of_loader(ids, &server))
}

#[cfg(target_os = "linux")]
#[test]
fn linux_a_kill_during_the_loaders_handoff_ends_that_runs_game_and_never_a_siblings() {
    let (_root, engine, mut loaders) = loaders_on_one_install("hub-handoff-kill");
    let mine = game_of(&engine, 0).expect("the loader's own game");
    let theirs = game_of(&engine, 1).expect("the sibling loader's own game");
    assert_ne!(mine.pid(), theirs.pid());
    // The sibling's game is followed already, as after its handoff.
    {
        let mut live = engine.live();
        live[1].process = Some(theirs.clone());
        live[1].on_loader = false;
    }
    assert_eq!(engine.kill_as(0, "a"), Ok(Killed::Ended));
    within(Duration::from_secs(5), || !mine.alive());
    assert!(!mine.alive(), "this run's game, found between two looks, ended with its loader");
    // Ended by the kill, or by itself once its game had gone.
    loaders[0].wait().unwrap();
    assert!(theirs.alive(), "the sibling's game runs on");
    assert!(!engine.live()[0].on_loader);
    assert!(theirs.kill());
    let _ = loaders[1].kill();
    loaders[1].wait().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn linux_a_kill_after_the_loaders_game_was_replaced_never_reaches_the_replacement() {
    let (_root, engine, mut loaders) = loaders_on_one_install("hub-handoff-replaced");
    let mine = game_of(&engine, 0).expect("the loader's own game");
    let theirs = game_of(&engine, 1).expect("the sibling loader's own game");
    // This run's game ends before the kill, so its id may be given to another process; the
    // sibling's game is followed by its own server.
    assert!(mine.kill());
    within(Duration::from_secs(5), || !mine.alive());
    {
        let mut live = engine.live();
        live[1].process = Some(theirs.clone());
        live[1].on_loader = false;
    }
    assert!(game_of(&engine, 0).is_none(), "no game of this run is left to follow");
    assert_eq!(engine.kill_as(0, "a"), Ok(Killed::Ended));
    loaders[0].wait().unwrap();
    assert!(theirs.alive(), "the other run's game is never taken for this one's");
    assert!(theirs.kill());
    let _ = loaders[1].kill();
    loaders[1].wait().unwrap();
}

#[test]
fn a_reserved_run_keeps_its_ports_until_stopped_despite_profile_edits() {
    let a = Server {
        endpoint: "a".into(),
        port: 7777,
        rcon_enabled: false,
        ..Server::default()
    };
    let b = Server {
        endpoint: "b".into(),
        port: 7777,
        rcon_enabled: false,
        ..Server::default()
    };
    let c = Server {
        endpoint: "c".into(),
        port: 7877,
        rcon_enabled: false,
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![a.clone(), b.clone(), c.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.reserve_start(0, &a).unwrap();
    engine.config().servers[0].port = 7877;
    engine.config().one_start_at_a_time = false; // Test the port reservation independently of startup pacing.
    assert!(engine.reserve_start(1, &b).unwrap_err().contains("shares a port"));
    assert_eq!(engine.reserve_start(2, &c), Ok(()), "the edited port is not reserved by a");
}

#[test]
fn queued_start_update_checks_both_the_profile_and_install_after_waiting() {
    let (root, server) = startable("queued-update-identity");
    let a = Server {
        endpoint: "a".into(),
        ..server
    };
    let b = Server {
        endpoint: "b".into(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![a.clone(), b],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let install = crate::paths::Real::of(Path::new(&a.folder)).unwrap();
    engine.live()[1].state = State::Updating;
    assert!(matches!(engine.reserve_blocking_update(0, &a, &install, None), Ok(None)));
    engine.live()[1].state = State::Stopped;
    engine.set_folder("a", root.join("new").display().to_string(), None).unwrap();
    assert!(engine.reserve_blocking_update(0, &a, &install, None).is_err());
    engine.remove_server(0).unwrap();
    assert!(engine.reserve_blocking_update(0, &a, &install, None).is_err());
    assert_eq!(engine.state_of(0), Some(State::Stopped));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn removing_api_reserves_every_shared_profile_and_persists_launch_changes_first() {
    let (root, server) = startable("shared-loader-remove");
    let a = Server {
        endpoint: "a".into(),
        use_server_api: true,
        auto_update_api: true,
        api_version: "1".into(),
        ..server
    };
    let b = Server {
        endpoint: "b".into(),
        folder: format!("{}{}.", a.folder, std::path::MAIN_SEPARATOR),
        ..a.clone()
    };
    let engine = Engine::new(
        Config {
            servers: vec![a.clone(), b],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let saved_path = root.join("fixture").join("config.json");
    engine.use_test_settings_target(&saved_path);
    engine.live()[1].state = State::Running;
    assert!(engine
        .remove_api_on_install(0, &a, |_| None, |_| panic!("active sibling was not reserved"))
        .is_err());
    assert!(engine.config().servers.iter().all(|s| s.use_server_api));
    engine.live()[1].state = State::Stopped;
    engine.fail_saves.store(true, Ordering::SeqCst);
    assert!(engine
        .remove_api_on_install(0, &a, |_| Some(42), |_| panic!("unmanaged process was ignored"))
        .unwrap_err()
        .contains("still running"));
    assert!(engine
        .remove_api_on_install(0, &a, |_| None, |_| panic!("removed before saving"))
        .unwrap_err()
        .contains("no ArkAPI files were removed"));
    assert!(engine
        .config()
        .servers
        .iter()
        .all(|s| s.use_server_api && s.auto_update_api && s.api_version == "1"));
    engine.fail_saves.store(false, Ordering::SeqCst);
    assert!(engine
        .remove_api_on_install(0, &a, |_| None, |_| panic!("removed while saving was disabled"))
        .unwrap_err()
        .contains("Saving settings is switched off"));
    assert!(!saved_path.exists());
    engine.config().no_save = false;
    let removed = engine.remove_api_on_install(
        0,
        &a,
        |_| None,
        |path| {
            assert_eq!(path, a.win64().as_path());
            assert!(engine.live().iter().all(|entry| entry.state == State::Busy));
            assert!(engine
                .config()
                .servers
                .iter()
                .all(|s| !s.use_server_api && !s.auto_update_api && s.api_version.is_empty()));
            let saved: Config = serde_json::from_slice(&fs::read(&saved_path).unwrap()).unwrap();
            assert_eq!(saved.servers.len(), 2);
            assert!(saved
                .servers
                .iter()
                .all(|s| !s.use_server_api && !s.auto_update_api && s.api_version.is_empty()));
            Ok(())
        },
    );
    assert_eq!(removed, Ok(2));
    assert!(engine.live().iter().all(|entry| entry.state == State::Stopped));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sibling_settlement_cannot_notify_a_later_queued_validation() {
    let server = Server {
        endpoint: "a".into(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![server],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let enqueue = |validate| {
        let (tx, rx) = mpsc::channel();
        let mut queue = lock(&engine.queue);
        queue_update(&mut queue, 0, validate);
        lock(&engine.update_waiters).push(("a".into(), tx));
        rx
    };
    let older = enqueue(false);
    let settled = engine.detach_sibling_updates(&[0]);
    let validation = enqueue(true);
    for done in settled {
        done.send(true).unwrap();
    }
    assert_eq!(older.try_recv(), Ok(true));
    assert_eq!(validation.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert!(matches!(lock(&engine.queue).front(), Some(Queued::Update(0, true))));
}

#[test]
fn a_typed_or_picked_folder_is_checked_and_kept_off_the_window_thread() {
    let root = TestDir::new("hub-folder-later");
    let owner = Server {
        name: "Owner".into(),
        endpoint: "owner".into(),
        folder: root.join("a").to_string_lossy().into_owned(),
        ..Server::default()
    };
    let fresh = Server {
        endpoint: "fresh".into(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![owner.clone(), fresh],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.set_folder_later("fresh".into(), owner.folder.clone());
    assert!(
        within(Duration::from_secs(5), || lock(&engine.toasts)
            .iter()
            .any(|t| t.contains("Owner already uses"))),
        "refused as Browse refuses"
    );
    assert!(engine.server(1).unwrap().folder.is_empty());
    let own = root.join("b").to_string_lossy().into_owned();
    engine.set_folder_later("fresh".into(), own.clone());
    assert!(within(Duration::from_secs(5), || engine.server(1).unwrap().folder == own));
}

#[test]
fn exit_waits_for_a_typed_folder() {
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                endpoint: "fresh".into(),
                ..Server::default()
            }],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    assert!(!engine.folder_changes_pending());
    let typed = std::env::temp_dir()
        .join(format!("hub-folder-exit-{}", std::process::id()))
        .to_string_lossy()
        .into_owned();
    engine.set_folder_later("fresh".into(), typed.clone());
    // Counted from the moment it's asked for, before the worker has run.
    assert!(engine.folder_changes_pending() || engine.server(0).unwrap().folder == typed);
    assert!(engine.wait_for_folder_changes(Duration::from_secs(5)));
    assert_eq!(
        engine.server(0).unwrap().folder,
        typed,
        "what the last save writes has the typed folder"
    );
    assert!(!engine.folder_changes_pending());
}

#[test]
fn a_refused_typed_folder_is_reported_to_the_close() {
    let root = TestDir::new("hub-folder-refused");
    let owner = Server {
        name: "Owner".into(),
        endpoint: "owner".into(),
        folder: root.join("a").to_string_lossy().into_owned(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![
                owner.clone(),
                Server {
                    endpoint: "fresh".into(),
                    ..Server::default()
                },
            ],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    assert!(engine.take_folder_failures().is_empty());
    engine.set_folder_later("fresh".into(), owner.folder.clone());
    assert!(engine.wait_for_folder_changes(Duration::from_secs(5)));
    let failures = engine.take_folder_failures();
    assert!(
        failures.len() == 1 && failures[0].contains("Owner already uses"),
        "the close learns why the folder was refused"
    );
    assert!(engine.take_folder_failures().is_empty(), "taken once");
    // A change that lands clears an earlier refusal for the server.
    engine.set_folder_later("fresh".into(), owner.folder.clone());
    assert!(engine.wait_for_folder_changes(Duration::from_secs(5)));
    engine.set_folder_later("fresh".into(), root.join("b").to_string_lossy().into_owned());
    assert!(engine.wait_for_folder_changes(Duration::from_secs(5)));
    assert!(engine.take_folder_failures().is_empty());
}

#[test]
fn an_older_folder_change_finishing_last_does_not_win() {
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                endpoint: "fresh".into(),
                ..Server::default()
            }],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let root = TestDir::new("hub-folder-order");
    let (slow, quick) = (
        root.join("slow").to_string_lossy().into_owned(),
        root.join("quick").to_string_lossy().into_owned(),
    );
    // A folder on a slow share was asked for first, then a local one, whose check finished first.
    let (older, newer) = (engine.folder_ticket("fresh"), engine.folder_ticket("fresh"));
    assert_eq!(engine.set_folder("fresh", quick.clone(), Some(newer)), Ok(()));
    assert_eq!(engine.set_folder("fresh", slow, Some(older)), Ok(()));
    assert_eq!(engine.server(0).unwrap().folder, quick);
}

#[test]
fn a_queued_start_never_starts_the_server_that_took_its_place() {
    let (root_b, b) = startable("queued-b");
    let (root_c, c) = startable("queued-c");
    let ready = |s: Server, id: &str| Server {
        endpoint: id.into(),
        port: spare_port(),
        rcon_enabled: false,
        ..s
    };
    let servers = vec![
        Server {
            endpoint: "a".into(),
            ..Server::default()
        },
        ready(b, "b"),
        ready(c.clone(), "c"),
    ];
    let engine = Engine::new(
        Config {
            servers,
            no_save: true,
            ..Config::default()
        },
        false,
    );
    // b was taken off the queue, then a was removed before its worker ran.
    engine.remove_server(0).unwrap();
    engine.queued_start(1, Some("b".into()), Some(false));
    assert!(!c.ini_dir().join("GameUserSettings.ini").exists(), "c was never prepared to start");
    assert_eq!(engine.state_of(1), Some(State::Stopped));
    fs::remove_dir_all(root_b).unwrap();
    fs::remove_dir_all(root_c).unwrap();
}

#[cfg(windows)]
#[test]
fn a_partly_updated_install_holds_back_every_profile_that_runs_from_it() {
    let (root, first) = startable("partly-shared");
    let twin = Server {
        endpoint: "twin".into(),
        folder: format!("{}\\", first.folder),
        port: spare_port(),
        rcon_enabled: false,
        ..first.clone()
    };
    let tools = std::env::temp_dir().join(format!("hub-partly-shared-tools-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tools);
    let servers = vec![
        Server {
            endpoint: "first".into(),
            ..first.clone()
        },
        twin,
    ];
    let engine = Engine::new(
        Config {
            servers,
            steamcmd_path: fake_steamcmd(&tools),
            update_retries: 1,
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.live()[0].partly_updated = true;
    let error = engine.start(1, None).unwrap_err();
    assert!(error.contains("partly"), "{error}");
    assert!(
        !first.ini_dir().join("GameUserSettings.ini").exists(),
        "nothing was prepared for the start"
    );
    // The other profile puts the install right, which ends the hold for every profile on it.
    rolled_back(&engine, 1);
    assert!(
        Path::new(&first.folder).join("ShooterGame").join("file.txt").is_file(),
        "the rollback went through"
    );
    assert!(!engine.live()[0].partly_updated, "the first profile's hold went with the repair");
    fs::remove_dir_all(root).unwrap();
    fs::remove_dir_all(tools).unwrap();
}

#[test]
fn an_update_or_rollback_waits_for_every_profile_on_the_install() {
    let (root, _, folder, server, _) = update_fixture("shared-update");
    let twin = Server {
        name: "Twin".into(),
        endpoint: "twin".into(),
        folder: format!("{}{}", server.folder, std::path::MAIN_SEPARATOR),
        map: "ScorchedEarth_WP".into(),
        ..server.clone()
    };
    let tools = root.join("tools");
    let config = Config {
        servers: vec![
            Server {
                endpoint: "first".into(),
                ..server.clone()
            },
            twin,
        ],
        servers_folder: root.to_string_lossy().into_owned(),
        shared_cache: true,
        update_retries: 1,
        steamcmd_path: fake_steamcmd(&tools),
        no_save: true,
        ..Config::default()
    };
    let engine = Engine::new(config, false);
    let server = engine.server(0).unwrap();
    engine.remember_download(&engine.config().update_cache());
    fs::remove_dir_all(folder.join("Engine").join("blocked")).unwrap();
    engine.live()[1].state = State::Running;
    assert!(
        engine.update_blocking(0, &server, false),
        "nothing was touched, so it may still start"
    );
    assert!(
        !folder.join("Engine").join("game.dll").exists(),
        "no file was replaced under the running twin"
    );
    assert!(lock(&engine.toasts)
        .iter()
        .any(|t| t.contains("wasn't updated") && t.contains("Twin")));
    rolled_back(&engine, 0);
    assert!(!folder.join("ShooterGame").join("file.txt").exists(), "nor by a rollback");
    assert!(lock(&engine.toasts)
        .iter()
        .any(|t| t.contains("was not rolled back") && t.contains("Twin")));
    // Once it stops, the update holds it, so it can't start halfway through.
    engine.live()[1].state = State::Stopped;
    let held = engine.hold_install(0).unwrap();
    assert_eq!(held, [1]);
    assert!(engine.start(1, None).is_err());
    assert_eq!(engine.state_of(1), Some(State::Busy));
    engine.release_all(&held);
    assert!(engine.update_blocking(0, &server, false));
    assert_eq!(fs::read(folder.join("Engine").join("game.dll")).unwrap(), b"new");
    assert_eq!(engine.state_of(1), Some(State::Stopped), "given back afterwards");
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn a_wipe_never_takes_a_world_another_running_server_keeps() {
    let (root, first) = startable("shared-wipe");
    let first = Server {
        name: "First".into(),
        endpoint: "first".into(),
        map: "TheIsland_WP".into(),
        ..first
    };
    let twin = Server {
        name: "Twin".into(),
        endpoint: "twin".into(),
        folder: format!("{}\\", first.folder),
        ..first.clone()
    };
    let elsewhere = Server {
        name: "Other map".into(),
        endpoint: "other".into(),
        map: "ScorchedEarth_WP".into(),
        ..first.clone()
    };
    fs::create_dir_all(first.saves_dir()).unwrap();
    let world = first.saves_dir().join("TheIsland_WP.ark");
    fs::write(&world, "world").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![first, twin, elsewhere],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.live()[1].state = State::Running;
    engine.live()[2].state = State::Running;
    for index in [1, 2] {
        let server = engine.server(index).unwrap();
        engine.live()[index].recovery_run = RunFiles::capture(&server, &launch::arguments(&server));
    }
    let error = engine.wipe_now(0).unwrap_err();
    assert!(
        error.contains("Nothing was wiped") && error.contains("Twin") && !error.contains("Other map"),
        "{error}"
    );
    assert!(world.is_file());
    // Another map on the same install keeps its world elsewhere, so it doesn't count.
    engine.live()[1].state = State::Stopped;
    assert_eq!(engine.hold_saves(0), Ok(vec![1]));
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn a_rollback_marks_every_profile_on_the_install_until_an_update() {
    let (root, first) = startable("rollback-marks");
    let twin = Server {
        endpoint: "twin".into(),
        folder: format!("{}\\", first.folder),
        auto_update: true,
        ..first.clone()
    };
    let other = Server {
        endpoint: "other".into(),
        folder: root.join("elsewhere").to_string_lossy().into_owned(),
        ..Server::default()
    };
    let tools = std::env::temp_dir().join(format!("hub-rollback-marks-tools-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tools);
    let servers = vec![
        Server {
            endpoint: "first".into(),
            auto_update: true,
            ..first.clone()
        },
        twin,
        other,
    ];
    let engine = Engine::new(
        Config {
            servers,
            steamcmd_path: fake_steamcmd(&tools),
            update_retries: 1,
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.rollback(0, "123".into(), true);
    within(Duration::from_secs(30), || engine.state_of(0) == Some(State::Stopped));
    let config = engine.config().clone();
    assert_eq!(config.servers[1].rollback_manifest, "123", "the twin runs the older build too");
    assert!(!config.servers[1].auto_update, "or it would update the rollback away");
    assert!(config.servers[2].rollback_manifest.is_empty());
    fs::remove_dir_all(root).unwrap();
    fs::remove_dir_all(tools).unwrap();
}

#[cfg(windows)]
#[test]
fn a_folder_not_made_yet_written_with_dot_dot_is_still_the_same_folder() {
    let root = TestDir::new("hub-not-made");
    let owner = Server {
        name: "Owner".into(),
        endpoint: "owner".into(),
        folder: root.join("a").to_string_lossy().into_owned(),
        ..Server::default()
    };
    let fresh = Server {
        endpoint: "fresh".into(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![owner, fresh],
            ..Config::default()
        },
        false,
    );
    let other_way = root.join("b").join("..").join("a").to_string_lossy().into_owned();
    assert!(!root.exists());
    assert!(same_folder(&root.join("a"), Path::new(&other_way)));
    assert!(engine.set_folder("fresh", other_way, None).unwrap_err().contains("\"..\""));
}

#[test]
fn switching_auto_update_off_only_calls_off_a_countdown() {
    let engine = Engine::new(
        Config {
            servers: vec![Server::default()],
            ..Config::default()
        },
        false,
    );
    engine.live()[0].state = State::Running;
    engine.auto_update_switched_off(0);
    assert!(!engine.live()[0].cancel.load(Ordering::Relaxed));
    engine.live()[0].state = State::Stopping;
    engine.auto_update_switched_off(0);
    assert!(
        !engine.live()[0].cancel.load(Ordering::Relaxed),
        "saving, so the restart must still happen"
    );
    engine.live()[0].countdown = Some(60);
    engine.auto_update_switched_off(0);
    assert!(engine.live()[0].cancel.load(Ordering::Relaxed));
}

#[test]
fn bulk_auto_update_off_calls_off_each_countdown() {
    let cluster = |id: &str| Server {
        cluster_id: id.into(),
        auto_update: true,
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![cluster("a"), cluster("a"), cluster("b")],
            ..Config::default()
        },
        false,
    );
    for index in 0..3 {
        let mut live = engine.live();
        live[index].state = State::Stopping;
        live[index].countdown = Some(60);
    }
    engine.change_servers(|s| s.cluster_id == "a", |s| s.auto_update = false);
    let cancelled: Vec<bool> = engine.live().iter().map(|l| l.cancel.load(Ordering::Relaxed)).collect();
    assert_eq!(cancelled, [true, true, false], "only the cluster that was switched off");
    assert!(!engine.config().servers[0].auto_update && engine.config().servers[2].auto_update);
    // Turning it on is no reason to call anything off.
    engine.change_servers(|_| true, |s| s.auto_update = true);
    assert!(!engine.live()[2].cancel.load(Ordering::Relaxed));
}

#[test]
fn restarting_all_leaves_stopped_servers_out_of_the_waiting_list() {
    let engine = Engine::new(
        Config {
            servers: vec![Server::default()],
            ..Config::default()
        },
        false,
    );
    engine.stop_all(None, 0, "", After::Restart);
    assert_eq!(engine.waiting_for(0), None);
}

#[test]
fn one_server_can_leave_the_queue_without_the_others() {
    let engine = Engine::new(
        Config {
            servers: ["a", "b", "c"]
                .into_iter()
                .map(|id| Server {
                    endpoint: id.into(),
                    ..Default::default()
                })
                .collect(),
            no_save: true,
            ..Default::default()
        },
        false,
    );
    lock(&engine.queue).extend([Queued::Start(0), Queued::UpdateStart(1, 0)]);
    lock(&engine.pending_restarts).extend([1, 2]);
    assert_eq!(engine.waiting_for(0), Some("start"));
    assert_eq!(engine.waiting_for(1), Some("update and restart"));
    assert_eq!(engine.waiting_for(2), Some("restart"));
    assert_eq!(engine.waiting_for(3), None);
    engine.live()[1].state = State::Stopping;
    engine.live()[1].countdown = Some(60);
    engine.cancel_waiting(1);
    assert!(engine.live()[1].cancel.load(Ordering::Relaxed), "a server counting down stays up");
    assert_eq!(engine.waiting_for(1), None);
    assert_eq!(engine.waiting_for(0), Some("start"));
    assert_eq!(engine.waiting_for(2), Some("restart"));
}

#[test]
fn nothing_is_fetched_ahead_while_other_steam_work_is_going() {
    let engine = Engine::new(
        Config {
            servers: vec![Server::default()],
            ..Config::default()
        },
        false,
    );
    let folder = std::env::temp_dir().join("hub-no-such-cache").join("UpdateCache");
    engine.config().servers_folder = folder.parent().unwrap().display().to_string();
    engine.cache_busy.store(true, Ordering::Release);
    assert!(!engine.fetch_ahead(0, &folder, Some("1")));
    assert!(engine.cache_busy.load(Ordering::Acquire), "someone else's work keeps its claim");
    engine.cache_busy.store(false, Ordering::Release);
    engine.live()[0].state = State::Updating;
    assert!(!engine.fetch_ahead(0, &folder, Some("1")));
    assert!(!engine.cache_busy.load(Ordering::Acquire));
}

#[test]
fn a_stalled_background_download_is_called_off() {
    let engine = Engine::new(Config::default(), false);
    engine.stop_stuck_fetch();
    assert!(!engine.fetch_cancel.load(Ordering::Relaxed));
    // Instants can't go back past when the PC started, so a PC up for less than the limit can't run this.
    let Some(long_ago) = Instant::now().checked_sub(FETCH_LIMIT + Duration::from_secs(1)) else {
        return;
    };
    *lock(&engine.fetch_began) = Some(long_ago);
    engine.stop_stuck_fetch();
    assert!(engine.fetch_cancel.load(Ordering::Relaxed));
}

#[test]
fn an_old_download_isnt_ready_when_a_newer_build_is_out() {
    let root = TestDir::new("hub-stale");
    let folder = root.join("UpdateCache");
    let apps = folder.join("steamapps");
    fs::create_dir_all(&apps).unwrap();
    fs::write(apps.join("appmanifest_2430930.acf"), TEST_STEAM_MANIFEST).unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![Server::default()],
            ..Config::default()
        },
        false,
    );
    engine.config().servers_folder = root.display().to_string();
    engine.remember_download(&folder);
    *lock(&engine.steam_app_info) = Some((Instant::now(), TEST_STEAM_APP_INFO.into()));
    engine.cache_busy.store(true, Ordering::Release);
    assert!(engine.fetch_ahead(0, &folder, Some("5")));
    assert!(!engine.fetch_ahead(0, &folder, Some("6")));
    assert!(!engine.fetch_ahead(0, &folder, None));
    fs::remove_dir_all(folder).unwrap();
}

#[test]
fn a_failed_download_ahead_leaves_the_server_running_and_waits() {
    let root = TestDir::new("hub-ahead");
    fs::create_dir(&root).unwrap();
    let folder = root.join("UpdateCache");
    let server = Server {
        endpoint: "running".into(),
        folder: root.join("server").to_string_lossy().into_owned(),
        ..Server::default()
    };
    let servers = vec![
        server.clone(),
        Server {
            endpoint: "stopped".into(),
            ..Server::default()
        },
    ];
    let engine = Engine::new(
        Config {
            servers,
            update_retries: 1,
            steamcmd_path: root.join("missing.exe").to_string_lossy().into_owned(),
            ..Config::default()
        },
        false,
    );
    {
        let mut live = engine.live();
        let current = &mut live[0];
        current.state = State::Running;
        current.applied_line = launch::arguments(&server);
        current.recovery_run = RunFiles::capture(&server, &current.applied_line);
        current.run_binds = Some(launch::effective(&server));
    }
    engine.config().servers_folder = root.display().to_string();
    assert!(
        engine.check_cache(&folder).is_ok(),
        "this test must reach the failing Steam download"
    );
    assert!(!engine.fetch_ahead(0, &folder, Some("1")));
    assert_eq!(engine.state_of(0), Some(State::Running));
    assert!(engine.live()[0].next_update_check.is_some());
    assert!(
        engine.live()[1].next_update_check.is_some(),
        "the other server mustn't try straight away"
    );
    assert!(!engine.cache_busy.load(Ordering::Acquire));
}

#[test]
fn cancelling_waiting_updates_keeps_waiting_starts() {
    let engine = Engine::new(Config::default(), false);
    lock(&engine.queue).extend([Queued::Start(0), Queued::Update(1, false), Queued::Update(2, false)]);
    engine.cancel_queued(true);
    assert_eq!(engine.queued(), 1);
    engine.cancel_queued(false);
    assert_eq!(engine.queued(), 0);
}

#[test]
fn one_minute_is_not_minutes() {
    assert!(countdown_text(60, "for a restart", &StopTexts::default()).starts_with("This server will stop in 1 minute for a restart"));
    let own = StopTexts {
        start: String::new(),
        minutes: "min".into(),
        seconds: "secs".into(),
        end: String::new(),
    };
    assert_eq!(countdown_text(60, "", &own), "This server will stop in 1 min");
}

#[test]
fn countdown_wording() {
    assert_eq!(
        countdown_text(300, "to update", &StopTexts::default()),
        "This server will stop in 5 minutes to update. Log out now to protect your progress."
    );
    assert_eq!(
        countdown_text(30, "x", &StopTexts::default()),
        "This server will stop in 30 seconds"
    );
    assert_eq!(countdown_text(5, "x", &StopTexts::default()), "5...");
    let own = StopTexts {
        start: String::new(),
        minutes: "mins".into(),
        seconds: "secs".into(),
        end: String::new(),
    };
    assert_eq!(countdown_text(120, "", &own), "This server will stop in 2 mins");
    assert_eq!(countdown_text(30, "", &own), "This server will stop in 30 secs");
}

#[test]
fn job_tracks_speed_and_time_left() {
    let mut job = Job::new("Getting ready");
    let stage = |done| Stage {
        phase: "Downloading",
        percent: Some(1.0),
        done,
        total: 1000,
    };
    job.apply(stage(0));
    assert_eq!(job.phase, "Downloading");
    assert_eq!(job.seconds_left(), None);
    job.last_time = Instant::now() - Duration::from_secs(4);
    job.apply(stage(400));
    assert!((job.bytes_per_second - 100.0).abs() < 5.0);
    assert!((5..=7).contains(&job.seconds_left().unwrap()));
}

#[test]
fn bans_edit_the_file_unless_the_player_is_connected() {
    let root = TestDir::new("hub-bans");
    let server = Server {
        folder: root.to_string_lossy().into_owned(),
        ..Server::default()
    };
    std::fs::create_dir_all(server.win64()).unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            ..Config::default()
        },
        false,
    );
    let id = "000E11A3B2C4D5E6F708192A3B4C5D6E";
    let lower = id.to_lowercase();
    engine.live()[0].state = State::Running;
    assert_eq!(
        engine.change_ban(0, id, true),
        Ok(true),
        "someone offline goes straight to the file"
    );
    assert_eq!(
        std::fs::read_to_string(server.ban_list()).unwrap(),
        format!("{lower},{lower},0\r\n")
    );
    assert_eq!(engine.change_ban(0, id, true), Ok(false), "already banned counts as done");
    assert_eq!(engine.change_ban(0, id, false), Ok(true));
    assert_eq!(std::fs::read_to_string(server.ban_list()).unwrap(), "");

    engine.live()[0].players.push(crate::logwatch::Player {
        name: "A".into(),
        id: lower.clone(),
        profile: String::new(),
    });
    engine.live()[0].state = State::Starting;
    assert!(engine.change_ban(0, id, true).is_err(), "a connected player needs the server");
    engine.live()[0].state = State::Updating;
    assert!(engine.change_ban(0, id, false).is_err(), "the list is left alone during an update");
}

#[test]
fn restart_warning_lasts_until_no_affected_run_remains() {
    let mut live = Live {
        applied_line: "Map?listen -usedynamicconfig".into(),
        ..Live::default()
    };
    for state in [State::Starting, State::Running, State::Stopping] {
        live.state = state;
        assert!(live.live_settings_restart_required(), "{state:?}");
    }
    live.state = State::Stopped;
    assert!(!live.live_settings_restart_required());
    live.state = State::Running;
    live.applied_line = "Map?listen -NoBattlEye".into();
    assert!(!live.live_settings_restart_required(), "a known clean start is not affected");
    live.dynamic_urls_at_launch = true;
    assert!(
        live.live_settings_restart_required(),
        "an earlier launch may still have left a local tuning URL"
    );
    live.dynamic_urls_at_launch = false;
    live.guessed_line_run = Some(Instant::now());
    assert!(
        live.live_settings_restart_required(),
        "a guessed line cannot rule out prior overrides"
    );
}

#[cfg(windows)]
#[test]
fn cancelling_a_countdown_releases_the_old_dynamic_refresh() {
    let server = Server {
        dynamic_enabled: true,
        rcon_enabled: false,
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![server],
            stop_countdown: true,
            skip_countdown_if_empty: false,
            allow_force_kill: false,
            ..Config::default()
        },
        false,
    );
    let old_session = {
        let mut live = engine.live();
        let entry = &mut live[0];
        entry.state = State::Running;
        entry.process = Process::open(std::process::id());
        assert!(entry.process.is_some());
        // RCON is off and a player is present, so even a failed cancellation cannot kill this process.
        entry.players.push(Player {
            name: "Online".into(),
            id: "player".into(),
            profile: String::new(),
        });
        entry.dynamic_refreshing = true;
        entry.cancel.clone()
    };
    engine.stop(0, 1, "", After::Nothing);
    engine.cancel_countdown(0);
    let deadline = Instant::now() + Duration::from_secs(60);
    while engine.state_of(0) == Some(State::Stopping) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(engine.state_of(0), Some(State::Running));
    assert!(
        !engine.live()[0].dynamic_refreshing,
        "a cancelled countdown must allow another refresh"
    );

    let endpoint = engine.server(0).unwrap().endpoint;
    assert!(!engine.refresh_dynamic_as(0, &endpoint), "normal HTTP polling does not need RCON");
    let mut live = engine.live();
    let entry = &mut live[0];
    assert!(entry.dynamic_retry.is_none(), "do not queue RCON retries if the run has it off");
    let new_session = entry.cancel.clone();
    entry.dynamic_refreshing = true;
    assert!(!entry.finish_dynamic_refresh(&old_session));
    assert!(entry.dynamic_refreshing, "the old worker cannot release a newer refresh");
    assert!(entry.finish_dynamic_refresh(&new_session));
    assert!(!entry.dynamic_refreshing);
}

#[test]
fn an_update_waiting_its_turn_is_queued_once() {
    let folder = std::env::temp_dir().join(format!("hub-update-once-{}", std::process::id()));
    let server = Server {
        folder: folder.to_string_lossy().into_owned(),
        ..Server::default()
    };
    fs::create_dir_all(server.program().parent().unwrap()).unwrap();
    fs::write(server.program(), b"x").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server.clone(), server.clone()],
            steamcmd_path: server.program().to_string_lossy().into_owned(),
            ..Config::default()
        },
        false,
    );
    engine.live()[0].state = State::Updating;
    (0..10).for_each(|_| engine.update(1, false));
    assert_eq!(lock(&engine.queue).len(), 1);
    let _ = fs::remove_dir_all(folder);
}

#[test]
fn toasts_waiting_for_a_minimised_window_stay_few() {
    let engine = Engine::new(Config::default(), false);
    (0..50).for_each(|i| engine.toast(i.to_string()));
    let toasts = lock(&engine.toasts);
    assert_eq!(toasts.len(), WAITING_TOASTS);
    assert_eq!(toasts.back().map(|t| t.text.as_str()), Some("49"), "the newest are the ones kept");
}

#[test]
fn an_explicit_failure_is_red_and_retained_without_keyword_matching() {
    use crate::notices::Tone;
    let engine = Engine::new(Config::default(), false);
    let text = "Windows didn't allow that change.";
    assert!(
        !crate::notices::sounds_failed(text),
        "this failure was missed by the old word check"
    );
    engine.toast_error(text);
    let toasts = lock(&engine.toasts);
    assert_eq!(toasts.back().map(|t| (t.tone, t.text.as_str())), Some((Tone::Bad, text)));
    drop(toasts);
    let notices = lock(&engine.notices);
    assert!(notices.unread_bad());
    assert_eq!(notices.list().front().map(|notice| notice.text.as_str()), Some(text));
    // These failures don't match the wording check, so their callers use toast_error.
    // `ui::guards::texts_the_word_check_misreads_state_their_own_tone` checks that they do.
    for missed in [
        "A server didn't stop, so the app stays open",
        "A file task is still in progress, so the app stays open",
        "The restart was called off, so your earlier settings weren't brought back",
        "Island was left running because the console isn't connected",
    ] {
        assert!(!crate::notices::sounds_failed(missed), "{missed}");
    }
}

#[test]
fn a_restart_whose_start_keeps_failing_is_reported_loudly() {
    use crate::notices::Tone;
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                name: "Island".into(),
                endpoint: "island".into(),
                ..Server::default()
            }],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let server = engine.server(0).unwrap();
    let run = engine.live()[0].run_generation;
    // Not installed, so every try is refused.
    engine.after_stop(0, &server, After::Timed, Local::now().date_naive(), Some(run));
    let notices = lock(&engine.notices);
    assert!(
        notices
            .list()
            .iter()
            .any(|n| n.tone == Tone::Bad && n.server == "Island" && n.text.starts_with("Didn't start")),
        "a planned restart that never starts again reaches the bell"
    );
    assert!(lock(&engine.toasts)
        .iter()
        .any(|t| t.tone == Tone::Bad && t.text.starts_with("Island: Didn't start")));
}

pub(crate) fn bad_toasts(engine: &Engine) -> usize {
    lock(&engine.toasts).iter().filter(|t| t.tone == crate::notices::Tone::Bad).count()
}

/// A limit of 10 seconds or more is there so a test can't hang, so a busy PC gets a minute. A shorter one is a real limit.
pub(crate) fn within(limit: Duration, done: impl Fn() -> bool) -> bool {
    let limit = if limit >= Duration::from_secs(10) {
        limit.max(Duration::from_secs(60))
    } else {
        limit
    };
    let began = Instant::now();
    while began.elapsed() < limit {
        if done() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    done()
}

pub(crate) fn noted(engine: &Engine, words: &str) -> usize {
    engine.live()[0].log.iter().filter(|line| line.contains(words)).count()
}

/// One server that isn't installed, so each start of it is refused.
fn refused() -> Arc<Engine> {
    Engine::new(
        Config {
            servers: vec![Server {
                name: "Island".into(),
                endpoint: "island".into(),
                ..Server::default()
            }],
            no_save: true,
            ..Config::default()
        },
        false,
    )
}

#[test]
fn a_start_that_fails_once_reserved_is_tried_again_and_reported() {
    let (root, server) = startable("restart-after-bump");
    let server = Server {
        name: "Island".into(),
        endpoint: "a".into(),
        port: spare_port(),
        rcon_enabled: false,
        ..server
    };
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let run = engine.live()[0].run_generation;
    // The program file is empty, so Windows refuses it after the start was reserved as a new run.
    engine.after_stop(0, &server, After::Timed, Local::now().date_naive(), Some(run));
    assert!(engine.live()[0].run_generation > run, "the start got as far as its reservation");
    assert_eq!(noted(&engine, "tries again"), START_TRIES as usize - 1);
    assert_eq!(bad_toasts(&engine), 1);
    fs::remove_dir_all(root).unwrap();
}

#[cfg(any(windows, target_os = "linux"))]
#[test]
fn a_retry_that_works_brings_the_server_back() {
    let (root, server) = startable("restart-retry-works");
    let server = Server {
        name: "Island".into(),
        endpoint: "a".into(),
        port: spare_port(),
        rcon_enabled: false,
        ..server
    };
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let run = engine.live()[0].run_generation;
    // The first try finds the empty program, and is refused. The second runs a harmless one.
    RUN_INSTEAD.set([None, Some(HARMLESS)]);
    engine.after_stop(0, &server, After::Timed, Local::now().date_naive(), Some(run));
    assert_eq!(noted(&engine, "tries again"), 1, "the first try was refused");
    assert_eq!(engine.state_of(0), Some(State::Starting));
    assert_eq!(bad_toasts(&engine), 0);
    engine.live()[0].process = None;
    let _ = fs::remove_dir_all(root);
}

/// A program that stays up harmlessly while it stands in for a started server.
#[cfg(windows)]
const HARMLESS: &str = r"C:\Windows\System32\where.exe";
#[cfg(target_os = "linux")]
const HARMLESS: &str = "sleep 30";

/// A Linux start returns once its game unit's helper runs and follows it as a loader until the game
/// appears, so the caller never waits for Proton and a start counts as made as a Windows spawn does.
#[cfg(target_os = "linux")]
#[test]
fn a_linux_start_follows_its_units_helper_until_the_game_appears() {
    let (root, server) = startable("linux-helper");
    let server = Server {
        endpoint: "a".into(),
        port: spare_port(),
        rcon_enabled: false,
        ..server
    };
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    RUN_INSTEAD.set([Some(HARMLESS), None]);
    assert_eq!(engine.start(0, Some("a")), Ok(()));
    {
        let live = engine.live();
        assert_eq!(live[0].state, State::Starting);
        assert!(
            live[0].on_loader && !live[0].game_seen,
            "the helper is followed until its game is found"
        );
    }
    let helper = engine.live()[0].process.take().unwrap();
    assert!(helper.kill());
    // SAFETY: the stand-in is this test's own child; reaping it leaves no zombie for other tests' scans.
    unsafe { libc::waitpid(helper.pid() as libc::pid_t, std::ptr::null_mut(), 0) };
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_queued_start_that_cannot_update_first_is_tried_again_and_says_so() {
    let engine = refused();
    engine.config().servers[0].folder = "Z:\\\0".into();
    engine.queued_start(0, Some("island".into()), Some(true));
    assert!(
        within(Duration::from_secs(5), || bad_toasts(&engine) == 1),
        "its folder can't be looked up"
    );
    assert_eq!(noted(&engine, "tries again"), START_TRIES as usize - 1);
}

#[test]
fn an_update_before_a_start_waits_for_a_busy_server() {
    let (root, server) = startable("update-waits-busy");
    let server = Server {
        endpoint: "a".into(),
        ..server
    };
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let install = crate::paths::Real::of(Path::new(&server.folder)).unwrap();
    engine.live()[0].state = State::Busy;
    assert!(
        matches!(engine.reserve_blocking_update(0, &server, &install, None), Ok(None)),
        "a restore ends by itself"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_restart_refused_while_still_stopping_is_tried_again_and_reported() {
    let engine = refused();
    let server = engine.server(0).unwrap();
    let run = engine.live()[0].run_generation;
    engine.live()[0].state = State::Stopping;
    engine.after_stop(0, &server, After::Timed, Local::now().date_naive(), Some(run));
    assert_eq!((noted(&engine, "tries again"), bad_toasts(&engine)), (START_TRIES as usize - 1, 1));
    // The same for one that can't even be tried.
    let engine = refused();
    engine.live()[0].state = State::Stopping;
    engine.start_refused(0, "island", None, "a backup was running");
    assert_eq!(bad_toasts(&engine), 1);
}

#[test]
fn a_hand_start_and_stop_end_the_retries() {
    let engine = refused();
    engine.queued_start(0, Some("island".into()), Some(false));
    assert_eq!(noted(&engine, "tries again"), 1);
    let server = engine.server(0).unwrap();
    engine.reserve_start(0, &server).unwrap();
    engine.stop(0, 0, "", After::Nothing);
    assert_eq!(engine.state_of(0), Some(State::Stopping), "stopped again by hand");
    engine.set_state(0, State::Stopped);
    thread::sleep(waits().start_retry_wait * (START_TRIES + 1));
    assert_eq!((noted(&engine, "tries again"), bad_toasts(&engine)), (1, 0));
}

#[test]
fn calling_it_off_during_a_try_ends_that_try() {
    for call_off in [(|engine| engine.cancel_queue()) as fn(&Engine), |engine| engine.kill(0)] {
        let (root, server) = startable("called-off-in-try");
        let server = Server {
            endpoint: "a".into(),
            port: spare_port(),
            rcon_enabled: false,
            ..server
        };
        let engine = Engine::new(
            Config {
                servers: vec![server],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        let run = engine.live()[0].run_generation;
        let mut plan = engine.plan_start(0, "a", None);
        DURING_START.set(Some(call_off));
        assert!(engine.try_start(&mut plan), "it is over");
        assert!(DURING_START.take().is_none(), "the try got as far as its probes");
        assert_eq!(engine.live()[0].run_generation, run, "nothing was reserved");
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn cancelling_what_waits_leaves_an_update_under_way_to_start_its_server() {
    let engine = refused();
    for cancel in [
        (|engine| engine.cancel_queue()) as fn(&Engine),
        |engine| engine.cancel_queued(false),
        |engine| engine.cancel_restarts(),
        |engine| engine.cancel_waiting(0),
    ] {
        let _plan = engine.plan_start(0, "island", None);
        engine.live()[0].state = State::Updating;
        cancel(&engine);
        assert!(engine.live()[0].start_retry.is_some(), "running work carries on");
    }
    engine.cancel_all_starts();
    assert!(engine.live()[0].start_retry.is_none(), "closing the app calls it off");
    let _plan = engine.plan_start(0, "island", None);
    engine.kill(0);
    assert!(engine.live()[0].start_retry.is_none(), "so does a force stop");
    // One that only waits for its next try is called off whatever else the server does.
    engine.live()[0].start_retry = Some((1, true));
    engine.cancel_queue();
    assert!(engine.live()[0].start_retry.is_none());
}

#[test]
fn a_try_that_was_called_off_says_so() {
    let engine = refused();
    let mut plan = engine.plan_start(0, "island", None);
    engine.cancel_queue();
    assert!(engine.try_start(&mut plan));
    assert_eq!((noted(&engine, "called off"), bad_toasts(&engine)), (1, 0), "before the try");
    let (root, server) = startable("called-off-noted");
    let server = Server {
        endpoint: "a".into(),
        port: spare_port(),
        rcon_enabled: false,
        ..server
    };
    let engine = Engine::new(
        Config {
            servers: vec![server],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let mut plan = engine.plan_start(0, "a", None);
    DURING_START.set(Some(|engine| engine.cancel_queue()));
    assert!(engine.try_start(&mut plan));
    assert_eq!(noted(&engine, "called off"), 1, "during it");
    fs::remove_dir_all(root).unwrap();
}

/// A stopped server whose update can only fail, with no download tool.
fn update_only_fails(name: &str) -> (PathBuf, Arc<Engine>) {
    let (root, server) = startable(name);
    let server = Server {
        name: "Island".into(),
        endpoint: "a".into(),
        ..server
    };
    let config = Config {
        servers: vec![server],
        servers_folder: root.to_string_lossy().into_owned(),
        update_retries: 1,
        steamcmd_path: root.join("missing.exe").to_string_lossy().into_owned(),
        no_save: true,
        ..Config::default()
    };
    (root, Engine::new(config, false))
}

#[test]
fn a_busy_server_is_waited_for_only_so_long() {
    let (root, engine) = update_only_fails("busy-limit");
    engine.live()[0].state = State::Busy;
    let worker = engine.clone();
    thread::spawn(move || worker.queued_start(0, Some("a".into()), Some(true)));
    assert!(
        within(Duration::from_secs(4), || noted(&engine, "tries again") > 0),
        "it gives the queue back, and retries off it"
    );
    engine.cancel_queue();
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_try_under_way_still_counts_as_waiting() {
    let engine = refused();
    let _plan = engine.plan_start(0, "island", None);
    for (state, waits) in [
        (State::Stopped, true),
        (State::Busy, true),
        (State::Updating, false),
        (State::Starting, false),
    ] {
        engine.live()[0].state = state;
        assert_eq!(engine.waiting_for(0), waits.then_some("start"), "{}", state.label());
        assert_eq!(engine.queued(), usize::from(waits));
    }
}

#[test]
fn a_server_held_for_anothers_update_is_waited_for() {
    let (root, engine) = update_only_fails("held-for-sibling");
    engine.config().servers.push(Server {
        endpoint: "b".into(),
        ..Server::default()
    });
    engine.live().push(Live {
        state: State::Updating,
        ..Live::default()
    });
    engine.live()[0].state = State::Busy;
    let worker = engine.clone();
    let start = thread::spawn(move || worker.queued_start(0, Some("a".into()), Some(true)));
    assert!(
        !within(waits().busy_wait * 4, || noted(&engine, "tries again") > 0),
        "no try is used up by it"
    );
    engine.cancel_queue();
    assert!(within(Duration::from_secs(5), || start.is_finished()));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn any_start_but_keep_runnings_own_gives_a_dying_server_fresh_tries() {
    let (root, server) = startable("fr5-fresh");
    let server = Server {
        endpoint: "a".into(),
        auto_start: true,
        port: spare_port(),
        rcon_enabled: false,
        ..server
    };
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let after = |deaths: u32, kept: bool| {
        let token = kept.then(|| engine.plan_start(0, "a", None).token);
        {
            let mut live = engine.live();
            live[0].state = State::Stopped;
            live[0].quick_deaths = deaths;
            live[0].keep_running_start = token;
        }
        engine.reserve_start_of(0, &server, None, token).unwrap();
        // Finish this simulated launch as try_start does. A live claim would
        // correctly prevent a second manual start from taking its place.
        let mut live = engine.live();
        live[0].start_retry = None;
        live[0].launching = false;
        live[0].quick_deaths
    };
    assert_eq!(after(7, true), 7, "its own try every few hours doesn't begin the quick ones over");
    assert_eq!(after(7, false), 0, "started by hand");
    assert_eq!(after(3, false), 3, "still within its tries");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_keep_running_start_given_up_holds_off_and_keeps_its_gap() {
    let (root, server) = startable("given-up-holds-off");
    let server = Server {
        endpoint: "a".into(),
        auto_start: true,
        port: spare_port(),
        rcon_enabled: false,
        ..server
    };
    let engine = Engine::new(
        Config {
            servers: vec![server],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let mut plan = engine.plan_start(0, "a", None);
    plan.once = true;
    // Reserved each time, which ends the pause Keep running set, and refused after that.
    for over in [false, false, true] {
        *lock(&engine.last_auto_start) = None;
        assert_eq!(engine.try_start(&mut plan), over);
        assert!(
            lock(&engine.last_auto_start).is_some(),
            "another server's start waits its gap after this one too"
        );
    }
    assert!(
        engine.live()[0]
            .auto_start_paused_until
            .is_some_and(|until| until > Instant::now() + Duration::from_secs(60)),
        "not tried again 15 seconds later"
    );
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn a_retried_start_passes_its_one_time_wipe_to_the_run_that_worked_alone() {
    let (root, server) = startable("one-shot-retried");
    let server = Server {
        endpoint: "a".into(),
        clear_item_traits: true,
        port: spare_port(),
        rcon_enabled: false,
        cluster_dir: format!("{}\\cluster", server.folder),
        ..server
    };
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            ..Config::default()
        },
        false,
    );
    engine.use_test_settings_target(&root.join("config.json"));
    let mut plan = engine.plan_start(0, "a", None);
    assert!(!engine.try_start(&mut plan), "the program is empty, so Windows refuses it");
    assert!(
        engine.config().one_shot_runs.is_empty() && engine.server(0).unwrap().clear_item_traits,
        "nothing ran"
    );
    RUN_INSTEAD.set([Some(r"C:\Windows\System32\where.exe"); 2]);
    assert!(engine.try_start(&mut plan), "started");
    assert!(
        engine.live()[0].applied_line.contains("-ForceClearItemTraits"),
        "the wipe isn't forgotten"
    );
    assert!(
        engine
            .config()
            .one_shot_runs
            .get("a")
            .is_some_and(|run| run.pid != 0 && !run.cleared),
        "and is known to be this run's"
    );
    // Force stopped before it is judged: the next start never runs it again.
    engine.kill(0);
    engine.live()[0].process = None;
    engine.set_state(0, State::Stopped);
    let mut plan = engine.plan_start(0, "a", None);
    assert!(engine.try_start(&mut plan));
    assert!(!engine.live()[0].applied_line.contains("-ForceClearItemTraits"));
    assert!(!engine.server(0).unwrap().clear_item_traits);
    engine.kill(0);
    engine.live()[0].process = None;
    let _ = fs::remove_dir_all(root);
}

#[test]
fn no_update_runs_once_called_off_during_the_wait() {
    let (root, engine) = update_only_fails("busy-called-off");
    // A backup is waited for with no limit, and the same call-off ends that.
    engine.live()[0].backing_up = true;
    let worker = engine.clone();
    let start = thread::spawn(move || worker.queued_start(0, Some("a".into()), Some(true)));
    assert!(within(Duration::from_secs(5), || engine.live()[0].start_retry.is_some()));
    engine.cancel_queue();
    engine.live()[0].backing_up = false;
    assert!(within(Duration::from_secs(5), || start.is_finished()));
    assert_eq!(
        (noted(&engine, "called off"), noted(&engine, "pdate failed"), bad_toasts(&engine)),
        (1, 0, 0)
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn an_update_that_panics_leaves_the_server_stopped() {
    let (root, engine) = update_only_fails("update-panics");
    let mut plan = engine.plan_start(0, "a", None);
    plan.update = true;
    PANIC_IN_UPDATE.set(true);
    assert!(!engine.try_start(&mut plan), "it is tried again");
    assert!(!PANIC_IN_UPDATE.get(), "the update was reached");
    assert_eq!(engine.state_of(0), Some(State::Stopped));
    assert!(engine.live()[0].job.is_none());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_restart_that_cannot_be_queued_says_so() {
    for after in [After::UpdateRestart, After::QueueRestart, After::Update] {
        let engine = Engine::new(
            Config {
                servers: vec![
                    Server {
                        endpoint: "first".into(),
                        ..Server::default()
                    },
                    Server {
                        name: "Island".into(),
                        endpoint: "a".into(),
                        ..Server::default()
                    },
                ],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        let server = engine.server(1).unwrap();
        let run = engine.live()[1].run_generation;
        DURING_START.set(Some(|engine| engine.remove_server(0).unwrap()));
        engine.after_stop(1, &server, after, Local::now().date_naive(), Some(run));
        assert_eq!((bad_toasts(&engine), engine.queued()), (1, 0));
    }
}

#[test]
fn a_list_that_shifts_during_a_try_leaves_no_retry_behind() {
    let (root, server) = startable("shifts-in-try");
    let server = Server {
        endpoint: "a".into(),
        port: spare_port(),
        rcon_enabled: false,
        ..server
    };
    let engine = Engine::new(
        Config {
            servers: vec![
                Server {
                    endpoint: "first".into(),
                    ..Server::default()
                },
                server,
            ],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let mut plan = engine.plan_start(1, "a", None);
    DURING_START.set(Some(|engine| engine.remove_server(0).unwrap()));
    assert!(!engine.try_start(&mut plan), "only the list changed, so it is tried again");
    assert!(
        engine.live()[0].start_retry.is_some_and(|(_, waiting)| waiting),
        "found at its new place"
    );
    assert!(
        !engine.try_start(&mut plan) && engine.try_start(&mut plan),
        "and given up in the end"
    );
    assert!(engine.live()[0].start_retry.is_none(), "so Keep running goes on");
    assert_eq!(bad_toasts(&engine), 1);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn calling_off_the_queue_ends_the_retries() {
    let engine = refused();
    let worker = engine.clone();
    let start = thread::spawn(move || worker.queued_start(0, Some("island".into()), Some(false)));
    assert!(within(Duration::from_secs(5), || noted(&engine, "tries again") > 0));
    engine.cancel_queue();
    start.join().unwrap();
    thread::sleep(waits().start_retry_wait * (START_TRIES + 1));
    assert_eq!((noted(&engine, "tries again"), bad_toasts(&engine)), (1, 0));
}

#[test]
fn a_hand_start_and_force_stop_end_the_retries() {
    let engine = refused();
    let worker = engine.clone();
    let start = thread::spawn(move || worker.queued_start(0, Some("island".into()), Some(false)));
    assert!(within(Duration::from_secs(5), || noted(&engine, "tries again") > 0));
    let server = engine.server(0).unwrap();
    engine.reserve_start(0, &server).unwrap();
    engine.kill(0);
    engine.set_state(0, State::Stopped);
    start.join().unwrap();
    thread::sleep(waits().start_retry_wait * (START_TRIES + 1));
    assert_eq!((noted(&engine, "tries again"), bad_toasts(&engine)), (1, 0));
}

#[test]
fn a_failing_timed_backup_is_reported_once_until_one_works() {
    let root = TestDir::new("hub-backup-streak");
    let server = Server {
        name: "Island".into(),
        endpoint: "island".into(),
        folder: root.to_string_lossy().into_owned(),
        ..Server::default()
    };
    let good = server.map.clone();
    fs::create_dir_all(server.saves_dir()).unwrap();
    fs::write(server.saves_dir().join(format!("{good}.ark")), b"world").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let back_up = |map: &str| {
        engine.config().servers[0].map = map.to_string();
        engine.backup_as(0, None, BackupKind::Timed).unwrap();
        assert!(within(Duration::from_secs(20), || !engine.live()[0].backing_up));
        thread::sleep(Duration::from_millis(100));
    };
    back_up("../bad");
    back_up("../bad");
    assert_eq!(bad_toasts(&engine), 1, "one alert for the streak");
    back_up(&good);
    assert_eq!(noted(&engine, "Backup saved"), 1);
    back_up("../bad");
    assert_eq!(bad_toasts(&engine), 2, "a backup that worked arms it again");
}

#[test]
fn a_backup_stopped_by_the_map_name_is_reported_once() {
    let server = Server {
        name: "Island".into(),
        endpoint: "island".into(),
        folder: std::env::temp_dir().join("reg_mod05").display().to_string(),
        map: "My Map".into(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    // As before an update or a wipe, whose callers only write it to the console.
    assert!(!engine.backup_blocking(0, &server, false, false));
    assert!(!engine.backup_blocking(0, &server, false, false));
    assert_eq!(bad_toasts(&engine), 1);
}

#[test]
fn a_slow_steamcmd_is_reported_while_its_server_is_updating() {
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                name: "Island".into(),
                endpoint: "island".into(),
                ..Server::default()
            }],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.set_state(0, State::Updating);
    engine.steam_line(0, " Update state (0x61) downloading, progress: 1.00 (1 / 2)".into());
    assert_eq!(bad_toasts(&engine), 0);
    engine.steam_line(0, steam::SLOW.into());
    assert_eq!((bad_toasts(&engine), noted(&engine, steam::SLOW)), (1, 1));
}

/// Two profiles on one install whose API is being installed.
fn api_pair(name: &str) -> (PathBuf, Server, Arc<Engine>) {
    let (root, server) = startable(name);
    let server = Server {
        endpoint: "a".into(),
        use_server_api: true,
        ..server
    };
    let twin = Server {
        name: "Twin".into(),
        endpoint: "b".into(),
        ..server.clone()
    };
    let engine = Engine::new(
        Config {
            servers: vec![server.clone(), twin],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.live()[0].api_latest = Some("2.0".into());
    (root, server, engine)
}

#[test]
fn an_api_install_holds_the_others_on_its_install_and_one_it_cannot_hold_is_tried_later() {
    let (root, server, engine) = api_pair("api-hold");
    engine.set_state(1, State::Running);
    let error = engine
        .install_api_with(0, &server, |_| panic!("nothing is installed under a running server"))
        .unwrap_err();
    assert!(error.contains("Twin"), "{error}");
    assert_eq!(engine.live()[0].api_failed, None, "that release isn't at fault");
    assert!(engine.live()[0].next_api_check.is_some());
    // Looked at before the server is stopped for it, so players aren't taken off for nothing.
    assert!(!engine.api_update_ready(0, &server) && !engine.api_update_ready(0, &server));
    assert_eq!(
        (noted(&engine, "waits, as Twin"), bad_toasts(&engine)),
        (1, 1),
        "said once, where it reaches someone"
    );
    engine.set_state(1, State::Stopped);
    assert!(engine.api_update_ready(0, &server));
    let seen = std::cell::Cell::new(None);
    engine
        .install_api_with(0, &server, |_| {
            seen.set(engine.state_of(1));
            Ok("2.0".into())
        })
        .unwrap();
    assert_eq!((seen.get(), engine.state_of(1)), (Some(State::Busy), Some(State::Stopped)));
    assert_eq!(engine.server(0).unwrap().api_version, "2.0");
    assert!(engine.install_api_with(0, &server, |_| Err("no".into())).is_err());
    assert_eq!(
        engine.live()[0].api_failed.as_deref(),
        Some("2.0"),
        "a release that won't install isn't tried over and over"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn reg_1222_o5_install_updates_every_profile_on_the_same_folder() {
    let (root, server, engine) = api_pair("api-shared-version");
    {
        let mut config = engine.config();
        config.servers[1].api_version = "2.0".into();
        config.servers[1].use_server_api = false;
        let mut live = engine.live();
        live[1].api_latest = Some("2.0".into());
        live[1].api_failed = Some("2.1".into());
        live[1].api_problem = Some("offline".into());
    }
    assert!(engine.install_api_with(0, &server, |_| Err("failed".into())).is_err());
    assert_eq!(engine.server(1).unwrap().api_version, "2.0");
    assert_eq!(engine.live()[1].api_problem.as_deref(), Some("offline"));

    engine.install_api_with(0, &server, |_| Ok("2.1".into())).unwrap();
    let twin = engine.server(1).unwrap();
    assert_eq!(twin.api_version, "2.1");
    assert!(!twin.use_server_api);
    assert_eq!(engine.live()[1].api_latest.as_deref(), Some("2.1"));
    assert!(engine.live()[1].api_failed.is_none());
    assert!(engine.live()[1].api_problem.is_none());
    assert_eq!(engine.state_of(1), Some(State::Stopped));

    engine.config().servers[1].folder.clear();
    engine.install_api_with(0, &server, |_| Ok("2.2".into())).unwrap();
    assert_eq!(engine.server(1).unwrap().api_version, "2.1");
    assert_eq!(engine.live()[1].api_latest.as_deref(), Some("2.1"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn reg_1222_o3_an_installed_release_is_the_newest_known() {
    let (root, server, engine) = api_pair("api-newest");
    engine.live()[0].api_problem = Some("GitHub couldn't be reached".into());
    engine.install_api_with(0, &server, |_| Ok("2.1".into())).unwrap();
    assert_eq!(engine.server(0).unwrap().api_version, "2.1");
    assert_eq!(engine.live()[0].api_latest.as_deref(), Some("2.1"), "2.0 was the old answer");
    assert!(engine.live()[0].api_problem.is_none());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_api_install_that_panics_is_a_failed_one() {
    let (root, server, engine) = api_pair("api-panic");
    let error = engine
        .install_api_with(0, &server, |_| panic!("an install that panics"))
        .unwrap_err();
    assert!(error.contains("stopped unexpectedly"), "{error}");
    assert_eq!(engine.state_of(1), Some(State::Stopped), "the other profile is let go");
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn a_start_puts_a_cut_off_api_install_right_or_does_not_happen() {
    use std::os::windows::fs::OpenOptionsExt;
    let (root, server) = startable("api-start");
    let server = Server {
        endpoint: "a".into(),
        use_server_api: true,
        port: spare_port(),
        rcon_enabled: false,
        ..server
    };
    let (win64, stage) = (server.win64(), server.win64().join(".hub-api-0123456789abcdef"));
    fs::create_dir_all(stage.join("old")).unwrap();
    fs::write(win64.join("AsaApiLoader.exe"), "new").unwrap();
    fs::write(stage.join("old").join("AsaApiLoader.exe"), "old").unwrap();
    fs::write(stage.join("plan.json"), r#"[["AsaApiLoader.exe",true]]"#).unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    // A spare port can be taken by another test before the start checks it.
    let start = || {
        for _ in 0..5 {
            match engine.start(0, None) {
                Err(error) if error.contains("already in use") => engine.config().servers[0].port = spare_port(),
                result => return result,
            }
        }
        panic!("no free port")
    };
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(stage.join("old").join("AsaApiLoader.exe"))
        .unwrap();
    let error = start().unwrap_err();
    assert!(error.contains("cut off"), "{error}");
    assert_eq!(engine.state_of(0), Some(State::Stopped));
    drop(held);
    // The loader isn't a real program, so the start itself fails, after the old one is back.
    assert!(start().unwrap_err().contains("Could not start the server"));
    assert_eq!(fs::read_to_string(win64.join("AsaApiLoader.exe")).unwrap(), "old");
    assert!(!stage.exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_timed_backup_that_fails_is_reported_loudly() {
    use crate::notices::Tone;
    // A world name that can't be used, so the backup fails before touching the disk.
    let server = Server {
        name: "Island".into(),
        endpoint: "island".into(),
        folder: std::env::temp_dir().join("reg_bak02").display().to_string(),
        map: "../bad".into(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![server],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.backup_as(0, None, BackupKind::Timed).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let bad = loop {
        let bad = lock(&engine.notices)
            .list()
            .iter()
            .any(|n| n.tone == Tone::Bad && n.server == "Island");
        if bad || Instant::now() > deadline {
            break bad;
        }
        thread::sleep(Duration::from_millis(20));
    };
    assert!(bad, "a failed timed backup reaches the bell");
}

#[test]
fn a_full_backup_that_fails_is_recorded_for_tools_but_never_alerts() {
    let server = Server {
        name: "Island".into(),
        endpoint: "island".into(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let requested = Local::now();
    // One that failed, and one that something was in the way of.
    for saved in [Ok((false, None)), Err("A backup or another task is already running".to_string())] {
        engine.backup_ended(0, &server, BackupKind::Full, requested, saved);
        assert!(matches!(engine.live()[0].last_full_backup, Some((at, Some((_, false)))) if at == requested));
    }
    // The tool that asked hears why, as the console does.
    let (saves, room) = (
        std::env::temp_dir().join(format!("full-why-{}", crate::config::new_id())),
        Local::now(),
    );
    engine.config().servers[0].folder = saves.to_string_lossy().into_owned();
    engine.live()[0].last_full_backup = Some((room, None));
    let there = engine.server(0).unwrap();
    assert!(engine.backup_picked(0, &there, true, true, false, false, None).is_none());
    engine.backup_ended(0, &there, BackupKind::Full, room, Ok((false, None)));
    let told = crate::web::full_backup_status(&engine.live()[0]);
    assert!(
        told["reason"]
            .as_str()
            .unwrap()
            .contains("isn't there. Check the server's map and save folder"),
        "{told}"
    );
    let _ = fs::remove_dir_all(saves);
    assert!(
        lock(&engine.notices).list().is_empty(),
        "as before tools could ask for one, it reaches no bell or webhook"
    );
    assert!(engine.live()[0].last_failure.is_none());
}

#[test]
fn a_list_edit_waits_only_for_edits_of_the_same_lists() {
    let queue: Arc<PlayerListQueue> = Arc::default();
    let key = |text: &str| vec![text.to_string()];
    let slow = queue.reserve(&key("a"));
    let copy = queue.reserve(&["a".to_string(), "b".to_string()]);
    let (other, same) = (queue.reserve(&key("c")), queue.reserve(&key("b")));
    let (done, result) = std::sync::mpsc::channel();
    let sent = done.clone();
    thread::spawn(move || other.run(|| sent.send("c").unwrap()));
    assert_eq!(
        result.recv_timeout(Duration::from_secs(10)),
        Ok("c"),
        "another server's list doesn't wait for a slow ban"
    );
    let sent = done.clone();
    thread::spawn(move || same.run(|| sent.send("b").unwrap()));
    assert!(
        result.recv_timeout(Duration::from_millis(300)).is_err(),
        "behind the copy over the same list, which is behind the ban"
    );
    slow.run(|| done.send("a").unwrap());
    copy.run(|| done.send("copy").unwrap());
    let order: Vec<_> = (0..3).map(|_| result.recv_timeout(Duration::from_secs(5)).unwrap()).collect();
    assert_eq!(order, ["a", "copy", "b"]);
}

#[cfg(windows)]
#[test]
fn a_wipe_waits_for_the_backup_holding_the_server() {
    let (root, server) = startable_alone("eng105-wait", "a");
    let server = Server {
        next_wipe: Some("2026-11-04".into()),
        ..server
    };
    let world = server.saves_dir().join(format!("{}.ark", server.map));
    fs::create_dir_all(server.saves_dir()).unwrap();
    fs::write(&world, "world").unwrap();
    let engine = saving_engine(&root, server);
    engine.live()[0].backing_up = true;
    let ends = {
        let engine = engine.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(500));
            engine.live()[0].backing_up = false;
        })
    };
    engine.wipe_if_due(0, NaiveDate::from_ymd_opt(2026, 11, 4).unwrap(), "a", None);
    ends.join().unwrap();
    assert!(!world.exists(), "the announced wipe happened once the backup let go");
    let _ = fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn a_wipe_that_failed_is_reported_and_never_done_late() {
    use crate::notices::Tone;
    let (root, server) = startable_alone("eng105-late", "a");
    let server = Server {
        next_wipe: Some("2026-11-04".into()),
        ..server
    };
    let world = server.saves_dir().join(format!("{}.ark", server.map));
    fs::create_dir_all(server.saves_dir()).unwrap();
    // Saved files with no world to back them up with, so the wipe is refused.
    fs::write(server.saves_dir().join("1.arkprofile"), "player").unwrap();
    let day = |day| NaiveDate::from_ymd_opt(2026, 11, day).unwrap();
    let bad = |engine: &Engine| lock(&engine.notices).list().iter().filter(|n| n.tone == Tone::Bad).count();
    let moved = |engine: &Engine| engine.server(0).unwrap().next_wipe.is_some_and(|date| date.as_str() > "2026-11-05");
    // Tried again at a later restart that day, but never on a day it wasn't set for.
    for next in [4, 5] {
        let _ = fs::remove_file(&world);
        fs::write(server.saves_dir().join("1.arkprofile"), "player").unwrap();
        let engine = saving_engine(&root, server.clone());
        engine.wipe_if_due(0, day(4), "a", None);
        assert_eq!(
            engine.server(0).unwrap().next_wipe,
            server.next_wipe,
            "nothing was deleted, so the date stands until the day ends"
        );
        assert_eq!(bad(&engine), 1, "a failed wipe reaches the bell");
        assert!(
            lock(&engine.notices).list()[0].text.contains("no world to back them up"),
            "with the true reason"
        );
        fs::write(&world, "world").unwrap();
        engine.wipe_if_due(0, day(next), "a", None);
        assert_eq!(world.exists(), next == 5);
        assert!(moved(&engine));
    }

    // Held by something the whole wait, then no restart that day at all.
    for held in [true, false] {
        let engine = saving_engine(&root, server.clone());
        engine.live()[0].writing_settings = held;
        engine.wipe_if_due(0, if held { day(4) } else { day(5) }, "a", None);
        assert!(world.exists() && moved(&engine) != held && bad(&engine) == 1);
        assert_eq!(lock(&engine.notices).list()[0].text.contains("missed"), !held);
    }
    let _ = fs::remove_dir_all(root);
}

/// As for a wipe date, which must be saved: the settings go to a file of the test's own.
fn saving_engine(root: &Path, server: Server) -> Arc<Engine> {
    let engine = Engine::new(
        Config {
            servers: vec![server],
            ..Config::default()
        },
        false,
    );
    engine.use_test_settings_target(&root.join("settings").join("config.json"));
    engine
}

#[test]
fn a_wipe_changed_during_its_backup_deletes_nothing() {
    let (root, world, server) = due_a_wipe("eng105-during");
    let changes: [fn(&Engine); 4] = [
        |engine| engine.config().servers[0].next_wipe = None,
        |engine| engine.config().servers[0].next_wipe = Some("2026-11-03".into()),
        |engine| engine.config().servers[0].restart_enabled = false,
        |engine| engine.kill(0),
    ];
    for change in changes {
        let engine = saving_engine(&root, server.clone());
        AFTER_WIPE_BACKUP.set(Some(change));
        engine.wipe_if_due(0, NaiveDate::from_ymd_opt(2026, 11, 4).unwrap(), "a", None);
        AFTER_WIPE_BACKUP.set(None);
        assert!(world.exists(), "the change made during the backup was ignored");
        assert!(lock(&engine.notices).list().is_empty(), "and that is no failure");
        assert_eq!(engine.state_of(0), Some(State::Stopped));
    }
    let _ = fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn n1_nothing_is_wiped_when_the_used_up_date_cant_be_saved() {
    use crate::notices::Tone;
    let (root, world, server) = due_a_wipe("eng105-unsaved");
    for scheduled in [true, false] {
        let engine = saving_engine(&root, server.clone());
        engine.fail_saves.store(true, Ordering::SeqCst);
        if scheduled {
            engine.wipe_if_due(0, NaiveDate::from_ymd_opt(2026, 11, 4).unwrap(), "a", None);
        } else {
            engine.wipe(0);
            let deadline = Instant::now() + Duration::from_secs(60);
            while engine.state_of(0) != Some(State::Stopped) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            let said = || lock(&engine.notices).list().iter().any(|n| n.tone == Tone::Bad);
            within(Duration::from_secs(10), said);
        }
        assert!(world.exists(), "the date on disk would wipe the next world too");
        assert_eq!(engine.server(0).unwrap().next_wipe, server.next_wipe, "the date stands");
        let notices: Vec<String> = lock(&engine.notices)
            .list()
            .iter()
            .filter(|n| n.tone == Tone::Bad)
            .map(|n| n.text.clone())
            .collect();
        assert!(notices.len() == 1 && notices[0].contains("nothing was wiped"), "{notices:?}");
        // With no date due there is nothing to save, so a wipe by hand goes ahead.
        engine.config().servers[0].next_wipe = None;
        if !scheduled {
            assert_eq!(engine.wipe_now(0), Ok(()));
            assert!(!world.exists());
        }
    }
    let _ = fs::remove_dir_all(root);
}

/// A server with a world, due to be wiped on 4 November.
fn due_a_wipe(name: &str) -> (PathBuf, PathBuf, Server) {
    let (root, server) = startable_alone(name, "a");
    let server = Server {
        next_wipe: Some("2026-11-04".into()),
        restart_enabled: true,
        ..server
    };
    fs::create_dir_all(server.saves_dir()).unwrap();
    let world = server.saves_dir().join(format!("{}.ark", server.map));
    fs::write(&world, "world").unwrap();
    (root, world, server)
}

#[cfg(windows)]
#[test]
fn a_manual_wipe_uses_up_a_due_date() {
    let (root, world, server) = due_a_wipe("eng105-manual");
    let later = "2099-01-01".to_string();
    for (date, kept) in [(server.next_wipe.clone(), false), (Some(later.clone()), true), (None, true)] {
        fs::write(&world, "world").unwrap();
        let engine = saving_engine(
            &root,
            Server {
                next_wipe: date.clone(),
                ..server.clone()
            },
        );
        engine.wipe(0);
        let deadline = Instant::now() + Duration::from_secs(60);
        while engine.state_of(0) != Some(State::Stopped) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        let said: Vec<String> = lock(&engine.notices).list().iter().map(|n| n.text.clone()).collect();
        assert!(!world.exists(), "{said:?} {:?} {:?}", engine.state_of(0), engine.live()[0].log);
        assert_eq!(
            engine.server(0).unwrap().next_wipe == date,
            kept,
            "{date:?}: the next restart would wipe the new world"
        );
    }
    // Nothing wiped leaves the date for the restart it was set for.
    fs::write(server.saves_dir().join("1.arkprofile"), "player").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    assert!(engine.wipe_now(0).is_err());
    assert_eq!(engine.server(0).unwrap().next_wipe, server.next_wipe);
    let _ = fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn a_wipe_partly_done_is_never_done_again() {
    use std::os::windows::fs::OpenOptionsExt;
    let (root, world, server) = due_a_wipe("eng105-partly");
    let folder = server.saves_dir().join("ZZ");
    for scheduled in [false, true] {
        fs::write(&world, "world").unwrap();
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("x.txt"), "x").unwrap();
        let engine = saving_engine(&root, server.clone());
        // Held so it can't be removed (FILE_FLAG_BACKUP_SEMANTICS opens a folder).
        let held = OpenOptions::new()
            .read(true)
            .share_mode(1 | 2)
            .custom_flags(0x0200_0000)
            .open(&folder)
            .unwrap();
        let day = NaiveDate::from_ymd_opt(2026, 11, 4).unwrap();
        if scheduled {
            engine.wipe_if_due(0, day, "a", None);
        } else {
            assert!(engine.wipe_now(0).is_err());
        }
        drop(held);
        assert!(!world.exists(), "the world had gone before it failed");
        assert_ne!(engine.server(0).unwrap().next_wipe, server.next_wipe);
        fs::write(&world, "the new world").unwrap();
        engine.wipe_if_due(0, day, "a", None);
        assert!(world.exists(), "wiped twice for one date");
    }
    let _ = fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn w2_a_rolling_copy_the_backup_removed_is_no_part_of_a_wipe() {
    use std::os::windows::fs::OpenOptionsExt;
    let (root, world, server) = due_a_wipe("eng105-rolling");
    let copy = server.saves_dir().join(format!("{}_01.11.2026_02.00.00.ark", server.map));
    fs::write(&copy, "older").unwrap();
    // Dated before the backup begins.
    fs::File::options()
        .write(true)
        .open(&copy)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(3600))
        .unwrap();
    let engine = saving_engine(&root, server.clone());
    // A reader denies delete sharing, so the world stays.
    let reader = OpenOptions::new().read(true).share_mode(1 | 2).open(&world).unwrap();
    assert!(engine.wipe_now(0).is_err());
    drop(reader);
    assert!(!copy.exists() && world.exists());
    assert_eq!(
        engine.server(0).unwrap().next_wipe,
        server.next_wipe,
        "the wipe deleted nothing, so it is still due"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_wipe_called_off_or_moved_while_it_waits_is_not_done() {
    let (root, world, server) = due_a_wipe("eng105-edit");
    let edits: [fn(&mut Server); 3] = [
        |s| s.next_wipe = None,
        |s| s.next_wipe = Some("2099-01-01".into()),
        |s| s.restart_enabled = false,
    ];
    for edit in edits {
        let engine = Engine::new(
            Config {
                servers: vec![server.clone()],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        engine.live()[0].backing_up = true;
        let edited = {
            let engine = engine.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(500));
                edit(&mut engine.config().servers[0]);
                engine.live()[0].backing_up = false;
            })
        };
        engine.wipe_if_due(0, NaiveDate::from_ymd_opt(2026, 11, 4).unwrap(), "a", None);
        edited.join().unwrap();
        assert!(world.exists(), "the change made during the wait was ignored");
        assert_eq!(engine.state_of(0), Some(State::Stopped));
    }
    let _ = fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn plans_after_a_stop_wait_out_the_end_of_the_session() {
    let day = NaiveDate::from_ymd_opt(2026, 11, 4).unwrap();
    let (root, world, server) = due_a_wipe("ui105-plans");
    let mods = server.mods_dir().join("7_x");
    type PlanCase = (&'static str, After, fn(&mut Server));
    let plans: [PlanCase; 5] = [
        ("wipe", After::Scheduled, |_| {}),
        ("update at a scheduled restart", After::Scheduled, |s| {
            (s.next_wipe, s.restart_update) = (None, true)
        }),
        ("mod reset", After::Scheduled, |s| {
            (s.next_wipe, s.reset_mods_on_restart, s.auto_managed_mods, s.mods) = (None, true, true, vec![7])
        }),
        ("update", After::Update, |s| s.next_wipe = None),
        ("update and restart", After::UpdateRestart, |s| s.next_wipe = None),
    ];
    for (what, after, set) in plans {
        for called_off in [true, false] {
            fs::write(&world, "world").unwrap();
            fs::create_dir_all(&mods).unwrap();
            let mut server = server.clone();
            set(&mut server);
            let engine = saving_engine(&root, server.clone());
            *lock(&engine.pretend_today) = Some(day);
            engine.pretend_session_ending.store(true, Ordering::SeqCst);
            let work = {
                let (engine, server) = (engine.clone(), server.clone());
                thread::spawn(move || engine.after_stop(0, &server, after, day, Some(0)))
            };
            thread::sleep(Duration::from_millis(700));
            let begun = (
                !world.exists(),
                engine.server(0).unwrap().next_wipe != server.next_wipe,
                engine.queued() > 0,
                !mods.exists(),
            );
            assert_eq!(
                begun,
                (false, false, false, false),
                "{what}: wiped, date used up, queued, mods reset, while Windows ends the session"
            );
            assert!(
                !work.is_finished() && engine.live()[0].after_stop,
                "{what}: it waits, and Keep running stays out of it"
            );
            if called_off {
                let began = Instant::now();
                engine.kill_all();
                work.join().unwrap();
                assert!(
                    began.elapsed() < Duration::from_secs(30) && world.exists() && mods.exists() && engine.queued() == 0,
                    "{what}: a force stop ends the wait and the plan"
                );
                continue;
            }
            engine.pretend_session_ending.store(false, Ordering::SeqCst);
            assert!(
                within(Duration::from_millis(10_000), || match what {
                    "wipe" => !world.exists(),
                    "mod reset" => !mods.exists(),
                    _ => engine.queued() > 0,
                }),
                "{what}: it goes on by itself: {:?}",
                engine.live()[0].log
            );
            engine.cancel_all_starts();
            work.join().unwrap();
            assert_eq!(engine.server(0).unwrap().next_wipe != server.next_wipe, what == "wipe", "{what}");
        }
    }
    // The session begins to end only once the wipe is under way: what follows it waits too.
    fs::write(&world, "world").unwrap();
    fs::create_dir_all(&mods).unwrap();
    let server = Server {
        reset_mods_on_restart: true,
        auto_managed_mods: true,
        mods: vec![7],
        restart_update: true,
        ..server
    };
    let engine = saving_engine(&root, server.clone());
    let work = {
        let (engine, server) = (engine.clone(), server.clone());
        thread::spawn(move || {
            AFTER_WIPE_BACKUP.set(Some(|engine| engine.pretend_session_ending.store(true, Ordering::SeqCst)));
            engine.after_stop(0, &server, After::Scheduled, day, Some(0));
        })
    };
    assert!(within(Duration::from_millis(10_000), || engine
        .pretend_session_ending
        .load(Ordering::SeqCst)));
    thread::sleep(Duration::from_millis(700));
    assert!(
        !work.is_finished() && world.exists() && mods.exists() && engine.queued() == 0,
        "nothing more is begun"
    );
    engine.kill_all();
    work.join().unwrap();
    assert!(world.exists() && mods.exists() && engine.queued() == 0);
    let _ = fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn a_wipe_still_backing_up_as_the_session_ends_wipes_nothing() {
    let (root, world, server) = due_a_wipe("ui105-wipe");
    let engine = saving_engine(&root, server.clone());
    AFTER_WIPE_BACKUP.set(Some(|engine| engine.pretend_session_ending.store(true, Ordering::SeqCst)));
    engine.wipe_if_due(0, NaiveDate::from_ymd_opt(2026, 11, 4).unwrap(), "a", None);
    AFTER_WIPE_BACKUP.set(None);
    assert!(world.exists(), "Windows would have cut it off partway");
    assert_eq!(engine.server(0).unwrap().next_wipe, server.next_wipe, "and it is still due");
    assert_eq!(bad_notices(&engine), [""; 0]);
    engine.pretend_session_ending.store(false, Ordering::SeqCst);
    engine.wipe_if_due(0, NaiveDate::from_ymd_opt(2026, 11, 4).unwrap(), "a", None);
    assert!(!world.exists(), "at the next restart that day");
    let _ = fs::remove_dir_all(root);
}

fn pretend_ending(engine: &Engine, ending: bool) {
    engine.pretend_session_ending.store(ending, Ordering::SeqCst);
}

fn wipe_day() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 11, 4).unwrap()
}

#[cfg(windows)]
fn pretend_today(engine: &Engine, day: NaiveDate) {
    *lock(&engine.pretend_today) = Some(day);
}

/// Whether something asks again and again whether the session still ends, with the server not held.
fn waits_out_the_session(engine: &Engine, index: usize) -> bool {
    let asked = || engine.session_asked.load(Ordering::SeqCst);
    within(Duration::from_millis(10_000), || engine.state_of(index) == Some(State::Stopped)) && {
        let from = asked();
        within(Duration::from_millis(10_000), || asked() >= from + 4)
    }
}

/// What follows a stop, on a thread of its own, with `during` run once its wipe has a backup.
fn after_stop_there(engine: &Arc<Engine>, index: usize, after: After, during: Option<fn(&Engine)>) -> thread::JoinHandle<()> {
    lock(&engine.pretend_today).get_or_insert(wipe_day());
    let (engine, server) = (engine.clone(), engine.server(index).unwrap());
    thread::spawn(move || {
        AFTER_WIPE_BACKUP.set(during);
        engine.after_stop(index, &server, after, wipe_day(), Some(0));
    })
}

#[cfg(windows)]
#[test]
fn a_wipe_stopped_by_a_shutdown_that_is_called_off_is_tried_once_more_that_day() {
    fn once(engine: &Engine) {
        pretend_ending(engine, true);
        AFTER_WIPE_BACKUP.set(None);
    }
    fn past_midnight(engine: &Engine) {
        once(engine);
        pretend_today(engine, wipe_day().succ_opt().unwrap());
    }
    let (root, world, server) = due_a_wipe("ui105-r2-wipe");
    // What happens as the backup is made, what is changed during the wait, whether it is wiped, whether the date
    // moves on, and how many notices.
    type Case = (&'static str, fn(&Engine), fn(&mut Server), bool, bool, usize);
    let cases: [Case; 5] = [
        ("called off", once, |_| {}, true, true, 0),
        ("ending again", |engine| pretend_ending(engine, true), |_| {}, false, false, 1),
        ("the next day", past_midnight, |_| {}, false, true, 1),
        ("restarts off", once, |s| s.restart_enabled = false, false, false, 0),
        ("no wipe any more", past_midnight, |s| s.next_wipe = None, false, false, 0),
    ];
    for (what, during, change, wiped, moved, notices) in cases {
        fs::write(&world, "world").unwrap();
        let engine = saving_engine(
            &root,
            Server {
                restart_update: true,
                ..server.clone()
            },
        );
        let work = after_stop_there(&engine, 0, After::Scheduled, Some(during));
        assert!(
            within(Duration::from_millis(10_000), || engine
                .pretend_session_ending
                .load(Ordering::SeqCst))
                && waits_out_the_session(&engine, 0),
            "{what}"
        );
        let log: Vec<String> = engine.live()[0].log.iter().cloned().collect();
        assert!(
            log.iter().any(|line| line.contains("Windows")) && !log.iter().any(|line| line.contains(WIPE_CALLED_OFF)),
            "{what}: nobody changed it: {log:?}"
        );
        assert!(world.exists() && engine.queued() == 0, "{what}: nothing is begun meanwhile");
        change(&mut engine.config().servers[0]);
        let due = engine.server(0).unwrap().next_wipe;
        pretend_ending(&engine, false);
        assert!(
            within(Duration::from_millis(10_000), || !world.exists()
                || engine.queued() > 0
                || bad_notices(&engine).len() == 1),
            "{what}"
        );
        assert!(
            within(Duration::from_millis(10_000), || {
                pretend_ending(&engine, false);
                work.is_finished()
            }),
            "{what}"
        );
        work.join().unwrap();
        assert_eq!(
            (
                !world.exists(),
                engine.server(0).unwrap().next_wipe != due,
                bad_notices(&engine).len()
            ),
            (wiped, moved, notices),
            "{what}: {:?}",
            bad_notices(&engine)
        );
        assert!(
            bad_notices(&engine)
                .iter()
                .all(|text| text.contains("Windows") && text.contains("2026-11-04")),
            "{what}: {:?}",
            bad_notices(&engine)
        );
        engine.cancel_all_starts();
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_mod_reset_or_api_install_that_waited_begins_nothing_as_the_session_ends() {
    let (root, _, server) = due_a_wipe("ui105-r2-hold");
    let mods = server.mods_dir().join("7_x");
    let server = Server {
        next_wipe: None,
        reset_mods_on_restart: true,
        auto_managed_mods: true,
        mods: vec![7],
        restart_update: false,
        ..server
    };
    // Its install is in use, so an API install tried is refused before any download, and says so.
    let twin = Server {
        name: "Twin".into(),
        endpoint: "b".into(),
        mods: Vec::new(),
        ..server.clone()
    };
    for after in [After::Scheduled, After::ApiUpdateRestart] {
        let engine = Engine::new(
            Config {
                servers: vec![server.clone(), twin.clone()],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        let reset = after == After::Scheduled;
        fs::create_dir_all(&mods).unwrap();
        if !reset {
            engine.live()[1].state = State::Running;
        }
        let begun = || !mods.exists() || bad_notices(&engine).iter().any(|text| text.contains("API install failed"));
        engine.live()[0].backing_up = true;
        let work = after_stop_there(&engine, 0, after, None);
        assert!(waits_out_the_session(&engine, 0), "it waits for the backup, and asks as it does");
        pretend_ending(&engine, true);
        engine.live()[0].backing_up = false;
        // Longer than a hold is waited for: the end of the session isn't counted against it.
        let ending = Instant::now();
        assert!(within(Duration::from_millis(10_000), || ending.elapsed() > waits().hold_wait) && waits_out_the_session(&engine, 0));
        assert!(!begun() && !work.is_finished(), "reset {reset}: {:?}", bad_notices(&engine));
        assert_eq!(engine.state_of(0), Some(State::Stopped), "and it isn't held meanwhile");
        pretend_ending(&engine, false);
        assert!(
            within(Duration::from_millis(10_000), begun),
            "reset {reset}: it goes on by itself: {:?}",
            engine.live()[0].log
        );
        engine.cancel_all_starts();
        work.join().unwrap();
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_plan_that_waits_follows_its_server_and_ends_with_a_start_by_hand() {
    let servers = || {
        ["x", "a"]
            .map(|id| Server {
                name: id.into(),
                endpoint: id.into(),
                ..Server::default()
            })
            .to_vec()
    };
    let waiting = |after| {
        let engine = Engine::new(
            Config {
                servers: servers(),
                no_save: true,
                ..Config::default()
            },
            false,
        );
        pretend_ending(&engine, true);
        let work = after_stop_there(&engine, 1, after, None);
        assert!(within(Duration::from_millis(5000), || engine.live()[1].after_stop) && waits_out_the_session(&engine, 1));
        (engine, work)
    };
    // Another server was removed meanwhile.
    let (engine, work) = waiting(After::UpdateRestart);
    engine.remove_server(0).unwrap();
    pretend_ending(&engine, false);
    work.join().unwrap();
    assert!(
        matches!(lock(&engine.queue).front(), Some(Queued::UpdateStart(0, _))),
        "{:?}",
        bad_notices(&engine)
    );
    assert!(bad_notices(&engine).is_empty() && !engine.live()[0].after_stop);
    // It was itself removed.
    let (engine, work) = waiting(After::UpdateRestart);
    engine.remove_server(1).unwrap();
    assert!(
        within(Duration::from_millis(2000), || work.is_finished()),
        "nothing is left to wait for"
    );
    work.join().unwrap();
    assert!(engine.queued() == 0 && bad_notices(&engine).is_empty());
    // Started by hand, with the session still ending.
    let (engine, work) = waiting(After::UpdateRestart);
    engine.reserve_start(1, &engine.server(1).unwrap()).unwrap();
    assert!(
        within(Duration::from_millis(2000), || !engine.live()[1].after_stop),
        "Keep running would stay off for ten minutes"
    );
    work.join().unwrap();
    assert!(
        engine.queued() == 0 && engine.live()[1].log.iter().any(|line| line.contains("started again before")),
        "{:?}",
        engine.live()[1].log
    );
}

#[test]
fn a_server_taken_out_of_the_line_still_has_its_turn_while_its_plan_waits() {
    let servers = ["x", "a"]
        .map(|id| Server {
            name: id.into(),
            endpoint: id.into(),
            ..Server::default()
        })
        .to_vec();
    let engine = Engine::new(
        Config {
            servers,
            no_save: true,
            ..Config::default()
        },
        false,
    );
    pretend_ending(&engine, true);
    lock(&engine.turn_stops).insert("a".into());
    let work = after_stop_there(&engine, 1, After::QueueUpdateRestart, None);
    assert!(within(Duration::from_millis(5000), || engine.live()[1].after_stop));
    let idle = Duration::from_millis(500);
    let turn = {
        let engine = engine.clone();
        thread::spawn(move || {
            TURN_IDLE.set(Some(idle));
            engine.wait_for_turn(&[(1, "a".into())]);
        })
    };
    // The places shift, and x's isn't a's.
    engine.remove_server(0).unwrap();
    // A turn begun later whose server just sits stopped is over once it was idle that long.
    let other = Engine::new(
        Config {
            servers: vec![Server {
                endpoint: "b".into(),
                ..Server::default()
            }],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let began = Instant::now();
    TURN_IDLE.set(Some(idle));
    other.wait_for_turn(&[(0, "b".into())]);
    assert!(began.elapsed() >= idle);
    assert!(
        !within(Duration::from_millis(1000), || turn.is_finished()),
        "its turn would be over, and it would stay down"
    );
    pretend_ending(&engine, false);
    work.join().unwrap();
    assert!(
        matches!(lock(&engine.queue).front(), Some(Queued::StartOnly(0))),
        "it comes back, without the update"
    );
    engine.live()[0].state = State::Running;
    turn.join().unwrap();
}

#[cfg(windows)]
#[test]
fn a_wait_for_the_end_of_the_session_past_midnight_wipes_nothing() {
    fn midnight(engine: &Engine) {
        pretend_today(engine, wipe_day().succ_opt().unwrap());
    }
    let (root, world, server) = due_a_wipe("ui105-r3");
    // When the session is ending, when the day ends, and whether it is wiped.
    for (what, waits, wiped) in [
        ("before the wipe", "first", false),
        ("as it waits to hold the server", "hold", false),
        ("during the backup, after a wait", "backup", false),
        ("during the backup, with no wait", "none", true),
        ("a wait that day", "same day", true),
    ] {
        fs::write(&world, "world").unwrap();
        let engine = saving_engine(
            &root,
            Server {
                restart_update: true,
                ..server.clone()
            },
        );
        engine.live()[0].backing_up = waits == "hold";
        pretend_ending(&engine, !matches!(waits, "hold" | "none"));
        let work = after_stop_there(&engine, 0, After::Scheduled, matches!(waits, "backup" | "none").then_some(midnight));
        if waits != "none" {
            assert!(waits_out_the_session(&engine, 0), "{what}");
            if waits == "hold" {
                pretend_ending(&engine, true);
                engine.live()[0].backing_up = false;
                assert!(waits_out_the_session(&engine, 0), "{what}");
            }
            if matches!(waits, "first" | "hold") {
                midnight(&engine);
            }
            assert!(world.exists() && bad_notices(&engine).is_empty(), "{what}");
            pretend_ending(&engine, false);
        }
        assert!(
            within(Duration::from_millis(10_000), || engine.queued() > 0),
            "{what}: the restart goes on"
        );
        work.join().unwrap();
        let now = engine.server(0).unwrap();
        assert_eq!(
            (!world.exists(), now.next_wipe != server.next_wipe, bad_notices(&engine).len()),
            (wiped, true, usize::from(!wiped)),
            "{what}: {:?}",
            bad_notices(&engine)
        );
        assert!(
            bad_notices(&engine).iter().all(|text| text.contains("2026-11-04 was missed")),
            "{what}: {:?}",
            bad_notices(&engine)
        );
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(root.join("settings").join("config.json")).unwrap()).unwrap();
        assert_eq!(
            saved["servers"][0]["next_wipe"].as_str(),
            now.next_wipe.as_deref(),
            "{what}: saved, so it isn't missed again after the app closes"
        );
        engine.cancel_all_starts();
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_force_stop_ends_the_waits_after_a_stop() {
    let (root, world, server) = due_a_wipe("eng101-r2");
    for after in [After::Scheduled, After::ApiUpdateRestart] {
        let engine = Engine::new(
            Config {
                servers: vec![Server {
                    reset_mods_on_restart: true,
                    restart_update: true,
                    ..server.clone()
                }],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        let stopped = engine.server(0).unwrap();
        engine.live()[0].backing_up = true;
        let began = Instant::now();
        let work = {
            let (engine, stopped) = (engine.clone(), stopped.clone());
            thread::spawn(move || engine.after_stop(0, &stopped, after, NaiveDate::from_ymd_opt(2026, 11, 4).unwrap(), Some(0)))
        };
        thread::sleep(Duration::from_millis(500));
        engine.kill_all();
        work.join().unwrap();
        assert!(began.elapsed() < Duration::from_millis(1500), "it waited on: {:?}", began.elapsed());
        engine.live()[0].backing_up = false;
        assert!(world.exists(), "the wipe was called off with the rest");
        assert_eq!(engine.queued(), 0, "no update and start is queued");
        let log: Vec<String> = engine.live()[0].log.iter().cloned().collect();
        assert!(
            !log.iter()
                .any(|line| line.contains("Couldn't start") || line.contains("Could not start")),
            "{log:?}"
        );
        assert_eq!(engine.server(0).unwrap().next_wipe, server.next_wipe);
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn keep_running_rechecks_itself_and_never_runs_twice() {
    let (root, server) = startable_alone("eng101-r4", "a");
    let server = Server {
        auto_start: true,
        ..server
    };
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let files = FileClaim::take(&[Path::new(&server.folder)]).unwrap();
    let due = || {
        let mut live = engine.live();
        live[0].offline_since = Instant::now().checked_sub(Duration::from_secs(60));
        live[0].auto_start_paused_until = None;
        *lock(&engine.last_auto_start) = None;
    };
    let said = |text: &str| engine.live()[0].log.iter().filter(|line| line.contains(text)).count();
    for _ in 0..2 {
        due();
        engine.auto_start(0, &server);
        within(Duration::from_secs(10), || said("Waiting for another task") > 0);
        thread::sleep(Duration::from_millis(200));
    }
    // Switched off while it waits for its files, which are then let go.
    engine.config().servers[0].auto_start = false;
    thread::sleep(Duration::from_millis(3500));
    drop(files);
    thread::sleep(Duration::from_millis(1500));
    assert_eq!(said("Waiting for another task"), 1, "two loops ran for one server");
    assert_eq!(
        said("Could not start the server"),
        0,
        "started though Keep running was off: {:?}",
        engine.live()[0].log
    );
    assert!(lock(&engine.notices).list().is_empty(), "and that is no failure");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn the_restart_turn_is_kept_while_what_follows_a_stop_waits() {
    let (root, _, server) = due_a_wipe("eng101-r5");
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            one_restart_at_a_time: true,
            ..Config::default()
        },
        false,
    );
    let abandoned =
        || *lock(&engine.restart_hold) = Some(("a".into(), Instant::now(), Instant::now().checked_sub(Duration::from_secs(60))));
    engine.live()[0].backing_up = true;
    let work = {
        let (engine, server) = (engine.clone(), server.clone());
        thread::spawn(move || engine.after_stop(0, &server, After::ApiUpdateRestart, Local::now().date_naive(), Some(0)))
    };
    thread::sleep(Duration::from_millis(500));
    abandoned();
    engine.release_restart_hold();
    assert!(
        lock(&engine.restart_hold).is_some(),
        "the next server's restart would begin on top of this one"
    );
    work.join().unwrap();
    abandoned();
    engine.release_restart_hold();
    assert!(lock(&engine.restart_hold).is_none(), "its start failed, so the next one goes ahead");
    let _ = fs::remove_dir_all(root);
}

fn a_day_passes(entry: &mut Live) {
    entry
        .backups_failing
        .iter_mut()
        .for_each(|(_, at)| *at -= chrono::TimeDelta::days(1));
}

#[test]
fn a_streak_of_lost_backups_or_failed_starts_is_reported_once() {
    use crate::notices::Tone;
    let (root, server) = startable_alone("dif103-r6", "a");
    let server = Server {
        auto_start: true,
        map: "../bad".into(),
        ..server
    };
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let bad = |engine: &Engine| lock(&engine.notices).list().iter().filter(|n| n.tone == Tone::Bad).count();
    let lost = |why: &str| {
        (0..6).for_each(|_| {
            engine.live()[0].backup_warning_at = Some(Instant::now());
            engine.timed_backup_missed(0, "a", why);
        })
    };
    let fails = || {
        engine.backup_as(0, Some("a"), BackupKind::Timed).unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while engine.live()[0].backing_up && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        thread::sleep(Duration::from_millis(200));
    };
    lost("one");
    assert_eq!(bad(&engine), 1);
    lost("two");
    assert_eq!(bad(&engine), 1, "reg N4: words that vary are the same failure");
    fails();
    fails();
    assert_eq!(bad(&engine), 2, "reg N4: another kind is worth another alert, once");
    lost("one");
    assert_eq!(bad(&engine), 2, "told already today");
    let told = || lock(&engine.toasts).iter().filter(|t| t.tone == Tone::Bad).count();
    let before = told();
    a_day_passes(&mut engine.live()[0]);
    lost("one");
    assert_eq!(told(), before + 1, "reg N4: and again a day later");
    let ahead = Local::now() + chrono::TimeDelta::days(30);
    engine.live()[0].backups_failing.iter_mut().for_each(|(_, at)| *at = ahead);
    lost("one");
    assert_eq!(told(), before + 2, "told by a clock that was ahead then");

    // Keep running tries again every 20 minutes. The same text is toasted each time it's reported.
    steam::mark_repair(Path::new(&server.folder)).unwrap();
    lock(&engine.toasts).clear();
    for _ in 0..3 {
        {
            let mut live = engine.live();
            live[0].offline_since = Instant::now().checked_sub(Duration::from_secs(60));
            live[0].auto_start_paused_until = None;
            *lock(&engine.last_auto_start) = None;
        }
        engine.auto_start(0, &server);
        thread::sleep(Duration::from_millis(1500));
    }
    assert_eq!(lock(&engine.toasts).iter().filter(|t| t.text.contains("Didn't start")).count(), 1);
    let _ = fs::remove_dir_all(root);
}

fn bad_notices(engine: &Engine) -> Vec<String> {
    lock(&engine.notices)
        .list()
        .iter()
        .filter(|n| n.tone == crate::notices::Tone::Bad)
        .map(|n| n.text.clone())
        .collect()
}

#[test]
fn m2_planned_starts_that_meet_never_end_each_other() {
    let (root, server) = startable_alone("eng101-m2", "a");
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let files = FileClaim::take(&[Path::new(&server.folder)]).unwrap();
    let go = || {
        let mut plan = engine.plan_start(0, "a", None);
        let engine = engine.clone();
        thread::spawn(move || {
            if !engine.try_start(&mut plan) {
                engine.keep_trying(plan);
            }
        })
    };
    let first = go();
    assert!(within(Duration::from_millis(2000), || engine.live()[0].start_waiting));
    // It calls the first off, which still has to notice.
    let second = go();
    first.join().unwrap();
    assert!(
        engine.live()[0].start_retry.is_some(),
        "nothing would start the server any more: {:?}",
        engine.live()[0].log
    );
    assert_eq!(bad_notices(&engine), [""; 0]);
    drop(files);
    second.join().unwrap();
    // The empty program can't run, which is as far as a start gets here.
    assert!(
        bad_notices(&engine).iter().any(|text| text.contains("Could not start the server")),
        "{:?}",
        bad_notices(&engine)
    );
    let _ = fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn a_server_counting_down_is_saved_as_the_session_ends() {
    let root = TestDir::new("hub-save-counting");
    let mut server = Server {
        endpoint: "counting".into(),
        folder: root.to_string_lossy().into_owned(),
        map: "TheIsland_WP".into(),
        rcon_enabled: true,
        rcon_password: "pw".into(),
        ..Server::default()
    };
    fs::create_dir_all(server.saves_dir()).unwrap();
    let world = server.saves_dir().join("TheIsland_WP.ark");
    let (addr, heard) = fake_console(world.clone(), Duration::from_millis(100));
    server.rcon_port = addr.port();
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    fixture_run(&engine, &server, State::Stopping);
    engine.live()[0].in_countdown = true;
    let ended = |saves: std::sync::mpsc::Receiver<()>| {
        saves
            .recv_timeout(Duration::from_secs(30))
            .is_err_and(|e| e == std::sync::mpsc::RecvTimeoutError::Disconnected)
    };
    assert!(ended(engine.save_all_worlds()) && world.is_file());
    assert_eq!(*lock(&heard), ["SaveWorld"]);
    // Where its world is isn't known: the wait ends by itself, and `session_end` bounds it meanwhile.
    engine.live()[0].run_world = None;
    let began = Instant::now();
    assert!(ended(engine.save_all_worlds()) && began.elapsed() < waits().save_new_world_wait + Duration::from_secs(10));
    // Past its countdown it saves by itself.
    engine.live()[0].in_countdown = false;
    assert!(ended(engine.save_all_worlds()));
    assert_eq!(lock(&heard).len(), 2, "{:?}", lock(&heard));
}

#[test]
fn an_end_of_the_session_that_never_comes_is_believed_for_ten_minutes() {
    let engine = Engine::new(
        Config {
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let start = Instant::now();
    let at = |minutes: u64| start + Duration::from_secs(minutes * 60);
    assert!(!engine.session_ending_at(false, at(0)));
    assert!(engine.session_ending_at(true, at(1)) && engine.session_ending_at(true, at(10)));
    assert!(
        !engine.session_ending_at(true, at(11)) && !engine.session_ending_at(true, at(300)),
        "crashes would stay silent for good"
    );
    // Over, and another one: it counts from its own beginning.
    assert!(!engine.session_ending_at(false, at(301)));
    assert!(engine.session_ending_at(true, at(302)) && engine.session_ending_at(true, at(311)));

    // Told once, and only when it has lasted.
    engine.pretend_session_ending.store(true, Ordering::SeqCst);
    *lock(&engine.session_end_seen) = None;
    engine.tell_session_stuck();
    assert_eq!(bad_notices(&engine), [""; 0]);
    let Some(long_ago) = Instant::now().checked_sub(SESSION_END_LIMIT) else {
        return;
    };
    *lock(&engine.session_end_seen) = Some((long_ago, false));
    for _ in 0..3 {
        engine.tell_session_stuck();
    }
    let told = bad_notices(&engine);
    assert!(told.len() == 1 && told[0].contains("for 10 minutes"), "{told:?}");
    assert!(!engine.session_ending(), "and everything goes on as usual");
    engine.pretend_session_ending.store(false, Ordering::SeqCst);
    engine.tell_session_stuck();
    assert!(lock(&engine.session_end_seen).is_none());
}

#[test]
fn a_planned_start_waits_out_the_end_of_the_session_without_a_try() {
    let (root, server) = startable_alone("ui105-plan", "a");
    let engine = Engine::new(
        Config {
            servers: vec![server],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.pretend_session_ending.store(true, Ordering::SeqCst);
    let mut plan = engine.plan_start(0, "a", None);
    for _ in 0..START_TRIES * 2 {
        assert!(!engine.try_start(&mut plan), "it waits");
    }
    let waiting =
        |engine: &Engine| engine.live()[0].start_retry.is_some_and(|(_, waits)| waits) && engine.live()[0].state == State::Stopped;
    assert!(
        plan.tried == 0 && waiting(&engine) && bad_notices(&engine).is_empty(),
        "no try, no alert: {:?}",
        bad_notices(&engine)
    );
    // Windows begins to end the session while a try is already on its way.
    engine.pretend_session_ending.store(false, Ordering::SeqCst);
    DURING_START.set(Some(|engine| engine.pretend_session_ending.store(true, Ordering::SeqCst)));
    assert!(!engine.try_start(&mut plan));
    assert!(
        plan.tried == 0 && waiting(&engine) && bad_notices(&engine).is_empty(),
        "{:?}",
        engine.live()[0].log
    );
    // It can be called off meanwhile.
    let mut other = engine.plan_start(0, "a", None);
    engine.cancel_start_retries();
    assert!(engine.try_start(&mut other));
    // Called off again: by itself it goes on.
    let mut plan = engine.plan_start(0, "a", None);
    assert!(!engine.try_start(&mut plan));
    let going = {
        let engine = engine.clone();
        thread::spawn(move || engine.keep_trying(plan))
    };
    engine.pretend_session_ending.store(false, Ordering::SeqCst);
    going.join().unwrap();
    // The empty program can't run, which is as far as a start gets here.
    assert!(
        bad_notices(&engine).iter().any(|text| text.contains("Could not start the server")),
        "{:?}",
        bad_notices(&engine)
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn m2_a_planned_start_raises_no_alert_while_another_still_waits() {
    let (root, server) = startable_alone("eng101-m2-hand", "a");
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let files = FileClaim::take(&[Path::new(&server.folder)]).unwrap();
    engine.start_in_background(0);
    assert!(within(Duration::from_millis(2000), || engine.live()[0].start_waiting));
    let mut plan = engine.plan_start(0, "a", None);
    let planned = {
        let engine = engine.clone();
        thread::spawn(move || {
            if !engine.try_start(&mut plan) {
                engine.keep_trying(plan);
            }
        })
    };
    // Longer than its three tries take.
    thread::sleep(Duration::from_millis(1800));
    assert_eq!(bad_notices(&engine), [""; 0], "the other is still going");
    assert!(engine.live()[0].start_retry.is_some(), "and may yet fail");
    drop(files);
    planned.join().unwrap();
    assert!(
        within(Duration::from_millis(5000), || !bad_notices(&engine).is_empty()),
        "whichever was refused says so"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn low1_low3_keep_running_stays_out_of_a_stops_work_and_of_its_own_switch() {
    let (root, server) = startable_alone("eng101-low1", "a");
    let server = Server {
        auto_start: true,
        ..server
    };
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let due = || {
        let mut live = engine.live();
        live[0].offline_since = Instant::now().checked_sub(Duration::from_secs(60));
        live[0].auto_start_paused_until = None;
        *lock(&engine.last_auto_start) = None;
    };
    // A wipe or API hold is under way, and the pause has run out.
    engine.live()[0].after_stop = true;
    due();
    engine.auto_start(0, &server);
    thread::sleep(Duration::from_millis(500));
    assert!(
        engine.live()[0].start_retry.is_none() && engine.live()[0].log.is_empty(),
        "{:?}",
        engine.live()[0].log
    );
    engine.live()[0].after_stop = false;
    // Switched off, and the files let go, within one wait.
    let files = FileClaim::take(&[Path::new(&server.folder)]).unwrap();
    due();
    engine.auto_start(0, &server);
    assert!(within(Duration::from_millis(2000), || engine.live()[0].start_waiting));
    engine.config().servers[0].auto_start = false;
    thread::sleep(Duration::from_millis(600));
    drop(files);
    thread::sleep(Duration::from_millis(1000));
    assert!(
        !engine.live()[0].log.iter().any(|line| line.contains("Could not start")),
        "{:?}",
        engine.live()[0].log
    );
    assert!(engine.live()[0].start_retry.is_none() && bad_notices(&engine).is_empty());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn low5_a_crash_as_the_countdown_is_cancelled_leaves_the_usual_pause() {
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                endpoint: "a".into(),
                auto_start: true,
                ..Server::default()
            }],
            no_save: true,
            stop_countdown: true,
            ..Config::default()
        },
        false,
    );
    engine.live()[0].state = State::Running;
    engine.stop(0, 30, "for a test", After::Restart);
    engine.cancel_countdown(0);
    engine.live()[0].state = State::Stopped;
    let left = || {
        engine.live()[0]
            .auto_start_paused_until
            .unwrap()
            .saturating_duration_since(Instant::now())
    };
    assert!(
        within(Duration::from_millis(5000), || left() <= engine.failed_start_wait()),
        "Keep running waits out the whole restart: {:?}",
        left()
    );
}

#[test]
fn low6_low7_only_a_force_stop_calls_a_plan_off_and_is_seen_as_the_plan_is_made() {
    let (root, _, server) = due_a_wipe("eng101-low6");
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.live()[0].backing_up = true;
    let work = {
        let (engine, server) = (engine.clone(), server.clone());
        thread::spawn(move || engine.after_stop(0, &server, After::ApiUpdateRestart, Local::now().date_naive(), Some(0)))
    };
    thread::sleep(Duration::from_millis(400));
    engine.reserve_start(0, &server).unwrap();
    work.join().unwrap();
    assert!(
        !engine.live()[0].log.iter().any(|line| line.contains("force stop")),
        "it was started, not force stopped: {:?}",
        engine.live()[0].log
    );
    // A force stop just before the plan is made.
    engine.set_state(0, State::Stopped);
    let cancel = engine.live()[0].cancel.clone();
    engine.kill(0);
    let mut plan = engine.plan_start_unless(0, "a", None, Some(&cancel), None);
    assert!(engine.live()[0].start_retry.is_none() && engine.try_start(&mut plan));
    assert_eq!(engine.state_of(0), Some(State::Stopped));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_second_start_says_the_first_is_waiting() {
    use crate::notices::Tone;
    let (root, server) = startable_alone("eng101-r7", "a");
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let files = FileClaim::take(&[Path::new(&server.folder)]).unwrap();
    for _ in 0..2 {
        engine.start_in_background(0);
        thread::sleep(Duration::from_millis(400));
    }
    let said = || {
        lock(&engine.toasts)
            .iter()
            .any(|t| t.tone == Tone::Info && t.text.contains("waiting"))
    };
    assert!(within(Duration::from_secs(10), said), "{:?}", *lock(&engine.toasts));
    thread::sleep(Duration::from_millis(3500));
    within(Duration::from_secs(10), || lock(&engine.toasts).iter().any(|t| t.tone == Tone::Bad));
    drop(files);
    assert_eq!(
        lock(&engine.toasts).iter().filter(|t| t.tone == Tone::Bad).count(),
        1,
        "only the start itself is refused"
    );
    let _ = fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn a_backup_folder_that_leads_nowhere_is_logged_once_per_change() {
    let (root, a) = startable_alone("pri504-r8-a", "a");
    let (b_root, b) = startable_alone("pri504-r8-b", "b");
    let gone = b_root.join("gone");
    let link = b_root.join("link");
    fs::create_dir_all(&gone).unwrap();
    fs::create_dir_all(a.backups_dir()).unwrap();
    assert!(crate::paths::junction(&link, &gone));
    let b = Server {
        backup_dir: link.join("sub").display().to_string(),
        ..b
    };
    let engine = Engine::new(
        Config {
            servers: vec![a.clone(), b],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let said = || engine.live()[0].log.iter().filter(|line| line.contains("leads nowhere")).count();
    for (there, times) in [(false, 1), (false, 1), (true, 1), (false, 2)] {
        if there {
            fs::create_dir_all(&gone).unwrap();
        } else {
            let _ = fs::remove_dir(&gone);
        }
        engine.shares_backups(0, &a);
        assert_eq!(said(), times);
    }
    let _ = fs::remove_dir(link);
    for root in [root, b_root] {
        let _ = fs::remove_dir_all(root);
    }
}

#[test]
fn a_server_that_never_stops_is_reported_loudly() {
    use crate::notices::Tone;
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                name: "Island".into(),
                endpoint: "island".into(),
                ..Server::default()
            }],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    {
        let mut live = engine.live();
        live[0].state = State::Starting;
        live[0].launching = true;
    }
    engine.stop(0, 0, "", After::Restart);
    let deadline = Instant::now() + Duration::from_secs(15);
    let told = || {
        lock(&engine.notices)
            .list()
            .iter()
            .any(|n| n.tone == Tone::Bad && n.text.contains("hasn't stopped"))
    };
    while !told() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    assert!(told(), "{:?}", engine.live()[0].log);
    engine.kill(0);
}

#[test]
fn a_hand_stop_that_never_ends_is_reported_loudly() {
    use crate::notices::Tone;
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                name: "Island".into(),
                endpoint: "island".into(),
                ..Server::default()
            }],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    {
        let mut live = engine.live();
        live[0].state = State::Starting;
        live[0].launching = true;
    }
    engine.stop(0, 0, "", After::Nothing);
    let told = || {
        lock(&engine.notices)
            .list()
            .iter()
            .any(|n| n.tone == Tone::Bad && n.text.contains("hasn't stopped"))
    };
    assert!(within(Duration::from_secs(15), told), "{:?}", engine.live()[0].log);
    engine.kill(0);
    // One that stops adds nothing.
    engine.live()[0].state = State::Starting;
    lock(&engine.notices).clear();
    engine.stop(0, 0, "", After::Nothing);
    engine.live()[0].state = State::Stopped;
    thread::sleep(waits().stopped_wait + Duration::from_secs(1));
    assert!(!told(), "{:?}", engine.live()[0].log);
}

#[cfg(windows)]
#[test]
fn a_server_ended_by_force_is_reported_once_per_streak() {
    use crate::notices::Tone;
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                name: "Island".into(),
                endpoint: "island".into(),
                ..Server::default()
            }],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let server = engine.server(0).unwrap();
    let told = || {
        lock(&engine.toasts)
            .iter()
            .filter(|t| t.tone == Tone::Bad && t.text.contains("ended by force"))
            .count()
    };
    let force = || {
        let mut child = std::process::Command::new("ping")
            .args(["-n", "60", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        engine.live()[0].state = State::Stopping;
        engine.live()[0].process = Process::open(child.id());
        let run = RunKey::capture(0, &server, &engine.live()[0]);
        engine.end_ignoring(&run, |entry| entry.state == State::Stopping);
        assert!(!child.wait().unwrap().success(), "it was ended");
        engine.live()[0].process = None;
    };
    force();
    assert_eq!(told(), 1);
    assert!(engine.live()[0]
        .log
        .iter()
        .any(|line| line.contains("ignored the shutdown request, killing it")));
    force();
    assert_eq!(told(), 1, "said once while it goes on");
    engine.worked(&server.endpoint, FORCED_END);
    force();
    assert_eq!(told(), 2);
}

#[cfg(windows)]
#[test]
fn only_a_stop_that_worked_ends_a_forced_end_streak() {
    let stop = |engine: &Arc<Engine>, minutes, after| {
        {
            let mut live = engine.live();
            live[0].state = State::Running;
            live[0].failing.insert(FORCED_END);
        }
        assert!(engine.stop_if(0, minutes, "", after, |_| true));
    };
    let streak = |engine: &Engine| engine.live()[0].failing.contains(FORCED_END);
    // Ended without a save, as its console never answered.
    let (root, _, engine, _, mut child) = empty_run("eng106-unsaved", 1);
    engine.config().stop_countdown = false;
    stop(&engine, 0, After::Nothing);
    // Not by waiting for it, which closes its input and so ends it.
    let until = Instant::now() + Duration::from_secs(30);
    while child.try_wait().unwrap().is_none() && Instant::now() < until {
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        child.try_wait().unwrap().is_some_and(|status| !status.success()),
        "ended without a save: {:?}",
        engine.live()[0].log
    );
    thread::sleep(Duration::from_millis(2500));
    assert!(streak(&engine), "it was ended by force once more");
    fs::remove_dir_all(root).unwrap();
    // Gone by itself while it counted down.
    let (root, _, engine, _, child) = empty_run("eng106-crash", 1);
    engine.config().skip_countdown_if_empty = false;
    stop(&engine, 30, After::Restart);
    assert!(within(Duration::from_secs(5), || engine.counting_down(0)));
    assert!(ended(child) || engine.live()[0].process.as_ref().is_some_and(|process| !process.alive()));
    {
        let mut live = engine.live();
        live[0].process = None;
        live[0].state = State::Stopped;
    }
    assert!(within(Duration::from_secs(15), || noted(&engine, "stopped during the countdown") == 1));
    thread::sleep(Duration::from_millis(1500));
    assert!(streak(&engine), "a crash is no stop that worked");
    engine.cancel_all_starts();
    let _ = fs::remove_dir_all(root);
    // Told to exit, and it did.
    let (addr, heard) = slow_console(std::env::temp_dir().join(format!("eng106-{}", std::process::id())), 0);
    let (root, _, engine, _, mut child) = empty_run("eng106-exit", addr.port());
    engine.config().stop_countdown = false;
    stop(&engine, 0, After::Nothing);
    assert!(
        within(Duration::from_secs(60), || lock(&heard).iter().any(|h| h == "DoExit")),
        "{:?}",
        lock(&heard)
    );
    drop(child.stdin.take());
    let _ = child.wait();
    assert!(within(Duration::from_secs(60), || !streak(&engine)), "{:?}", engine.live()[0].log);
    let _ = fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn a_crash_in_the_countdown_goes_on_to_what_was_planned_but_a_hand_stop_ends_there() {
    for after in [After::Restart, After::Nothing] {
        let (root, _, engine, _, child) = empty_run("eng122-crash", 1);
        engine.config().skip_countdown_if_empty = false;
        engine.config().stop_countdown = true;
        engine.live()[0].state = State::Running;
        lock(&engine.pending_restarts).push(0);
        engine.stop(0, 30, "", after);
        assert!(within(Duration::from_secs(5), || engine.counting_down(0)));
        let token = engine.live()[0].cancel.clone();
        ended(child);
        {
            let mut live = engine.live();
            live[0].process = None;
            live[0].state = State::Stopped;
        }
        let crashed = || noted(&engine, "The server stopped during the countdown, so what was planned goes ahead");
        if after == After::Restart {
            assert!(within(Duration::from_secs(10), || crashed() == 1), "{:?}", engine.live()[0].log);
            // The 5 s every stop waits before what follows it, then the start, which has no program to run.
            assert!(
                within(Duration::from_secs(20), || noted(&engine, "Couldn't start, so it tries again") > 0),
                "{:?}",
                engine.live()[0].log
            );
            let left = engine.live()[0]
                .auto_start_paused_until
                .map(|at| at.saturating_duration_since(Instant::now()));
            assert!(
                left.is_none_or(|left| left <= engine.failed_start_wait()),
                "the usual pause, not the whole restart's: {left:?}"
            );
            assert_eq!(*lock(&engine.pending_restarts), [0], "only the queue's own plans use it up");
        } else {
            assert!(
                within(Duration::from_secs(10), || engine.live()[0].stop_after.is_none()),
                "nothing is planned any more"
            );
            assert!(within(Duration::from_secs(5), || lock(&engine.pending_restarts).is_empty()));
            thread::sleep(Duration::from_millis(6500));
            assert_eq!(
                (crashed(), noted(&engine, "Couldn't start"), engine.state_of(0)),
                (0, 0, Some(State::Stopped)),
                "{:?}",
                engine.live()[0].log
            );
        }
        assert!(
            Arc::ptr_eq(&token, &engine.live()[0].cancel) && !token.load(Ordering::Relaxed),
            "nothing was called off"
        );
        assert_eq!((noted(&engine, "Countdown cancelled"), noted(&engine, "Saving World")), (0, 0));
        engine.cancel_all_starts();
        let _ = fs::remove_dir_all(root);
    }
}

#[cfg(windows)]
#[test]
fn a_cancelled_countdown_is_told_in_chat_unless_a_planned_one_was_for_an_empty_server() {
    // What follows, whether a player is on, whether an empty server gets messages, and whether chat says so.
    for (n, (after, player, quiet_if_empty, told)) in [
        (After::Scheduled, true, true, true),
        (After::Scheduled, false, true, false),
        (After::Scheduled, false, false, true),
        (After::Restart, false, true, true),
    ]
    .into_iter()
    .enumerate()
    {
        let (addr, heard) = slow_console(std::env::temp_dir().join(format!("eng122-{n}-{}", std::process::id())), 0);
        let (root, _, engine, _, child) = empty_run(&format!("eng122-cancel-{n}"), addr.port());
        {
            let mut config = engine.config();
            (config.stop_countdown, config.skip_countdown_if_empty, config.skip_messages_if_empty) = (true, false, quiet_if_empty);
        }
        {
            let mut live = engine.live();
            live[0].state = State::Running;
            live[0].roster_at = Some(Instant::now());
            if player {
                live[0].players.push(Player {
                    name: "on".into(),
                    id: "1".into(),
                    profile: String::new(),
                });
            }
        }
        lock(&engine.pending_restarts).push(0);
        engine.stop(0, 30, "", after);
        assert!(within(Duration::from_secs(10), || engine.live()[0].countdown.is_some()));
        engine.cancel_countdown(0);
        assert!(within(Duration::from_secs(10), || engine.state_of(0) == Some(State::Running)));
        assert!(within(Duration::from_secs(5), || lock(&engine.pending_restarts).is_empty()) && engine.live()[0].stop_after.is_none());
        assert_eq!(noted(&engine, "Countdown cancelled, not shutting down."), 1);
        let chat = || lock(&heard).iter().any(|line| line.contains("Shutdown cancelled!"));
        if told {
            assert!(within(Duration::from_secs(10), chat), "case {n}: {:?}", lock(&heard));
        } else {
            thread::sleep(Duration::from_millis(1500));
            assert!(!chat(), "case {n}: {:?}", lock(&heard));
        }
        assert!(!ended(child) && noted(&engine, "goes ahead") == 0);
        assert!(!lock(&heard).iter().any(|line| line == "SaveWorld" || line == "DoExit"));
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(windows)]
#[test]
fn a_stop_by_hand_that_cannot_save_is_told_each_time_and_drops_what_was_planned() {
    for after in [After::Nothing, After::Restart, After::Update, After::QueueRestart] {
        let (root, server, engine, _, child) = empty_run("eng122-unsaved", 1);
        engine.config().stop_countdown = false;
        for times in 1..=2 {
            {
                let mut live = engine.live();
                live[0].state = State::Running;
                live[0].run_binds = Some(launch::Effective {
                    guessed: true,
                    ..launch::effective(&server)
                });
            }
            lock(&engine.notices).clear();
            lock(&engine.pending_restarts).push(0);
            assert!(engine.stop_if(0, 0, "", after, |_| true));
            assert!(
                within(Duration::from_secs(5), || engine.state_of(0) == Some(State::Running)),
                "{:?}",
                engine.live()[0].log
            );
            let told = || {
                lock(&engine.notices)
                    .list()
                    .iter()
                    .any(|n| n.tone == crate::notices::Tone::Bad && n.text.contains("It was left running, as"))
            };
            assert!(within(Duration::from_secs(5), told), "time {times}: {:?}", engine.live()[0].log);
        }
        assert_eq!(noted(&engine, "The stop didn't go ahead."), 2);
        assert!(engine.live()[0].stop_after.is_none() && lock(&engine.pending_restarts).is_empty());
        assert!(engine.live()[0].auto_start_paused_until.is_none());
        assert!(!ended(child));
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(windows)]
#[test]
fn a_stop_that_saves_forgets_that_one_was_left_undone() {
    let (addr, heard) = slow_console(std::env::temp_dir().join(format!("eng122-told-{}", std::process::id())), 0);
    let (root, _, engine, _, mut child) = empty_run("eng122-told", addr.port());
    engine.config().stop_countdown = false;
    {
        let mut live = engine.live();
        live[0].state = State::Running;
        live[0].left_told = Some(Local::now());
    }
    engine.stop(0, 0, "", After::Nothing);
    assert!(
        within(Duration::from_secs(60), || lock(&heard).iter().any(|h| h == "DoExit")),
        "{:?}",
        lock(&heard)
    );
    drop(child.stdin.take());
    let _ = child.wait();
    assert!(within(Duration::from_secs(30), || engine.live()[0].left_told.is_none()));
    let _ = fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn a_restart_is_on_disk_before_the_game_is_told_to_exit() {
    let settings = std::env::temp_dir().join(format!("hub-mark-{}/config.json", crate::config::new_id()));
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let kept = Arc::new(Mutex::new(None));
    let (file, seen) = (settings.clone(), kept.clone());
    let at_exit = move || *lock(&seen) = Some(fs::read_to_string(&file).unwrap_or_default());
    let (addr, _) = console_with(settings.with_extension("ark"), 0, at_exit);
    let (root, _, engine, _, mut child) = empty_run("mark-exit", addr.port());
    engine.use_test_settings_target(&settings);
    engine.config().no_save = false;
    engine.config().stop_countdown = false;
    engine.live()[0].state = State::Running;
    engine.stop(0, 0, "", After::Restart);
    assert!(
        within(Duration::from_secs(60), || lock(&kept).is_some()),
        "{:?}",
        engine.live()[0].log
    );
    let kept: serde_json::Value = serde_json::from_str(&lock(&kept).take().unwrap()).unwrap();
    assert_eq!(kept["down_marks"]["mark-exit"]["planned"], true, "{}", kept["down_marks"]);
    drop(child.stdin.take());
    let _ = child.wait();
    engine.cancel_all_starts();
    let _ = fs::remove_dir_all(root);
    let _ = fs::remove_dir_all(settings.parent().unwrap());
}

#[cfg(windows)]
#[test]
fn a_server_still_starting_is_ended_without_a_countdown_or_a_save() {
    let (root, _, engine, _, mut child) = empty_run("eng122-starting", 1);
    engine.config().stop_countdown = true;
    engine.live()[0].state = State::Starting;
    engine.stop(0, 30, "", After::Restart);
    assert!(!engine.counting_down(0), "there is nothing to call off");
    assert!(
        within(Duration::from_secs(10), || noted(&engine, "Server killed") == 1),
        "{:?}",
        engine.live()[0].log
    );
    assert!(engine.config().down_marks["eng122-starting"].planned);
    let until = Instant::now() + Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() && Instant::now() < until {
        thread::sleep(Duration::from_millis(50));
    }
    assert!(child.try_wait().unwrap().is_some_and(|status| !status.success()), "ended by force");
    {
        let mut live = engine.live();
        live[0].process = None;
        live[0].state = State::Stopped;
    }
    assert!(
        within(Duration::from_secs(20), || noted(&engine, "Couldn't start, so it tries again") > 0),
        "what follows the stop: {:?}",
        engine.live()[0].log
    );
    assert_eq!(
        (noted(&engine, "Saving World"), noted(&engine, "countdown"), bad_toasts(&engine)),
        (0, 0, 0),
        "{:?}",
        engine.live()[0].log
    );
    engine.cancel_all_starts();
    let _ = fs::remove_dir_all(root);
}

/// A server still preparing to launch, which a stop can only wait out, at an install with no program.
fn stuck_starting(id: &str) -> Arc<Engine> {
    let folder = std::env::temp_dir()
        .join(format!("hub-{id}-{}", crate::config::new_id()))
        .display()
        .to_string();
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                name: id.into(),
                endpoint: id.into(),
                folder,
                ..Server::default()
            }],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    {
        let mut live = engine.live();
        live[0].state = State::Starting;
        live[0].launching = true;
    }
    engine
}

fn unstick(engine: &Engine) {
    let mut live = engine.live();
    live[0].launching = false;
    live[0].state = State::Stopped;
}

#[test]
fn a_server_that_never_stops_gives_up_its_turn_and_what_was_planned() {
    let engine = stuck_starting("eng122-stuck");
    lock(&engine.turn_stops).insert("eng122-stuck".into());
    lock(&engine.pending_restarts).push(0);
    engine.stop(0, 0, "", After::QueueUpdateRestart);
    assert!(
        within(Duration::from_secs(20), || noted(
            &engine,
            "what was planned after its stop was left out"
        ) == 1),
        "{:?}",
        engine.live()[0].log
    );
    assert!(lock(&engine.turn_stops).is_empty() && lock(&engine.pending_restarts).is_empty());
    assert!(engine.live()[0].stop_after.is_none() && lock(&engine.queue).is_empty());
    let left = engine.live()[0]
        .auto_start_paused_until
        .unwrap()
        .saturating_duration_since(Instant::now());
    assert!(left <= engine.failed_start_wait(), "{left:?}");
    engine.kill(0);
}

#[test]
fn a_force_stop_in_the_wait_after_a_stop_calls_off_what_was_planned() {
    let engine = stuck_starting("eng122-forced");
    engine.stop(0, 0, "", After::Restart);
    thread::sleep(Duration::from_millis(1500));
    engine.kill(0);
    unstick(&engine);
    let pause = engine.live()[0].auto_start_paused_until;
    thread::sleep(Duration::from_secs(5) + waits().stopped_wait + Duration::from_secs(1));
    assert_eq!(
        (
            noted(&engine, "Couldn't start"),
            noted(&engine, "called off"),
            noted(&engine, "hasn't stopped")
        ),
        (0, 0, 0),
        "{:?}",
        engine.live()[0].log
    );
    assert_eq!(engine.live()[0].auto_start_paused_until, pause, "the force stop's own pause stays");
    assert_eq!(engine.state_of(0), Some(State::Stopped));
}

#[test]
fn what_follows_a_stop_is_done_once_the_server_is_seen_stopped_and_its_plan_then_goes() {
    let engine = stuck_starting("eng122-done");
    engine.stop(0, 0, "", After::Update);
    assert!(engine.live()[0].stop_after == Some(After::Update));
    unstick(&engine);
    // Its update waits in the queue, which nothing pumps here.
    assert!(within(Duration::from_secs(15), || lock(&engine.queue).len() == 1));
    assert!(matches!(lock(&engine.queue).front(), Some(Queued::Update(0, false))));
    assert!(
        within(Duration::from_secs(5), || engine.live()[0].stop_after.is_none()),
        "its stop is over"
    );
    assert!(!engine.live()[0].after_stop);
}

/// Only run by name, as it waits out the 5 minutes a stop gives a server that ignores it.
#[cfg(windows)]
#[test]
#[ignore = "takes over 5 minutes"]
fn slow_eng122_a_server_that_ignores_its_exit_is_ended_and_then_restarted() {
    let (addr, heard) = slow_console(std::env::temp_dir().join(format!("eng122-ignores-{}", std::process::id())), 0);
    let (root, _, engine, _, mut child) = empty_run("eng122-ignores", addr.port());
    engine.config().stop_countdown = false;
    engine.live()[0].state = State::Running;
    engine.stop(0, 0, "", After::Restart);
    assert!(
        within(Duration::from_secs(60), || lock(&heard).iter().any(|h| h == "DoExit")),
        "{:?}",
        lock(&heard)
    );
    let asked = Instant::now();
    while child.try_wait().unwrap().is_none() && asked.elapsed() < Duration::from_secs(400) {
        thread::sleep(Duration::from_secs(1));
    }
    assert!(child.try_wait().unwrap().is_some_and(|status| !status.success()), "ended by force");
    assert!(asked.elapsed() > Duration::from_secs(290), "after {:?}", asked.elapsed());
    {
        let mut live = engine.live();
        live[0].process = None;
        live[0].state = State::Stopped;
    }
    assert_eq!(noted(&engine, "Server ignored the shutdown request, killing it"), 1);
    assert!(engine.live()[0].failing.contains(FORCED_END), "the streak goes on");
    assert!(
        within(Duration::from_secs(30), || noted(&engine, "Couldn't start, so it tries again") > 0),
        "{:?}",
        engine.live()[0].log
    );
    engine.cancel_all_starts();
    let _ = fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn the_stop_button_asks_before_ending_a_server_that_cannot_be_reached() {
    // Nothing answers: nothing is stopped, and the user is asked about this very run.
    let (root, server, engine, _, child) = empty_run("eng122-button", 1);
    engine.config().stop_countdown = false;
    engine.live()[0].state = State::Running;
    engine.stop_by_user(0, 0, "", After::Nothing);
    assert!(within(Duration::from_secs(30), || lock(&engine.no_rcon).is_some()));
    assert_eq!(engine.state_of(0), Some(State::Running));
    assert_eq!(engine.live()[0].auto_start_paused_until, None);
    let asked = lock(&engine.no_rcon).take().unwrap();
    assert!(asked.index == 0 && asked.endpoint == server.endpoint && asked.generation == engine.live()[0].run_generation);
    // The answer ends that run, and nothing else.
    lock(&engine.pending_restarts).push(0);
    engine.live()[0].state = State::Stopped;
    engine.kill_unreachable(&asked);
    assert!(lock(&engine.toasts)
        .iter()
        .any(|t| t.text.contains("That server run already ended; nothing was stopped")));
    assert_eq!((engine.live()[0].exit_asked, lock(&engine.pending_restarts).len()), (false, 1));
    engine.live()[0].state = State::Running;
    engine.kill_unreachable(&asked);
    assert!(engine.live()[0].exit_asked && engine.live()[0].auto_start_paused_until.is_some() && lock(&engine.pending_restarts).is_empty());
    assert_eq!(noted(&engine, "Server killed"), 1);
    assert!(ends(child));
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn a_stop_for_now_takes_the_place_of_a_countdown() {
    for (n, after) in [After::Nothing, After::QueueRestart, After::Scheduled].into_iter().enumerate() {
        let (addr, heard) = slow_console(std::env::temp_dir().join(format!("overtake-{n}-{}", std::process::id())), 0);
        let (root, server, engine, _, child) = empty_run(&format!("overtake-{n}"), addr.port());
        (engine.config().stop_countdown, engine.config().skip_countdown_if_empty) = (true, false);
        engine.live()[0].state = State::Running;
        lock(&engine.pending_restarts).push(0);
        engine.stop(0, 30, "", after);
        assert!(within(Duration::from_secs(10), || engine.live()[0].countdown.is_some()));
        let first = engine.live()[0].cancel.clone();
        // One with a countdown of its own, or a restart, is told of the one under way and changes nothing.
        for (minutes, what) in [(5, After::Nothing), (0, After::Restart)] {
            assert!(!engine.stop_from_dashboard(0, &server.endpoint, minutes, "", what, None, None));
            let why = engine.stop_refusal(0, what);
            assert!(
                why.contains("countdown is already running") && why.to_lowercase().contains("cancel"),
                "{why}"
            );
        }
        assert!(engine.counting_down(0) && Arc::ptr_eq(&first, &engine.live()[0].cancel) && !first.load(Ordering::Relaxed));
        assert!(engine.stop_from_dashboard(0, &server.endpoint, 0, "", After::Nothing, None, None));
        {
            let live = engine.live();
            assert!(first.load(Ordering::Relaxed) && !Arc::ptr_eq(&first, &live[0].cancel));
            assert!(live[0].state == State::Stopping && live[0].stop_after == Some(After::Nothing));
            assert!(!live[0].in_countdown && live[0].countdown.is_none());
        }
        assert!(lock(&engine.pending_restarts).is_empty(), "what the countdown was for is off");
        assert!(within(Duration::from_secs(20), || lock(&heard)
            .iter()
            .any(|line| line.contains("DoExit"))));
        // The first stop's own worker wakes up to a stop that isn't its own.
        thread::sleep(Duration::from_millis(1500));
        assert_eq!(noted(&engine, "Countdown cancelled, not shutting down."), 0);
        assert!(!lock(&heard).iter().any(|line| line.contains("Shutdown cancelled!")));
        assert!(!engine.live()[0].cancel.load(Ordering::Relaxed));
        assert!(!engine.live()[0].respawn_next_start && engine.live()[0].stop_after == Some(After::Nothing));
        assert_eq!(engine.stop_refusal(0, After::Nothing), "The server is already stopping.");
        engine.kill_as(0, &server.endpoint).unwrap();
        assert!(ends(child));
        fs::remove_dir_all(root).unwrap();
    }
}

fn plain_servers(count: usize) -> Arc<Engine> {
    let servers = (0..count).map(|n| Server {
        name: format!("Map {n}"),
        endpoint: format!("map-{n}"),
        ..Server::default()
    });
    let config = Config {
        servers: servers.collect(),
        no_save: true,
        ..Config::default()
    };
    Engine::new(config, false)
}

#[test]
fn a_stop_for_now_leaves_the_countdown_of_a_group_alone() {
    let engine = plain_servers(2);
    engine.config().stop_countdown = true;
    let id = engine.server(0).unwrap().endpoint;
    for entry in engine.live().iter_mut() {
        (entry.state, entry.in_countdown, entry.countdown, entry.stop_group) = (State::Stopping, true, Some(60), Some(7));
    }
    assert!(!engine.stop_from_dashboard(0, &id, 0, "", After::Nothing, None, None));
    assert!(engine
        .live()
        .iter()
        .all(|entry| countdown_cancellable(entry) && !entry.cancel.load(Ordering::Relaxed)));
    assert!(engine
        .stop_refusal(0, After::Nothing)
        .ends_with("Cancel the countdown first, then try again."));
    engine.live()[0].state = State::Stopped;
    assert_eq!(engine.stop_refusal(0, After::Nothing), "The server isn't running");
}

#[test]
fn a_start_of_a_server_the_app_runs_says_so() {
    let engine = plain_servers(1);
    let name = engine.server(0).unwrap().name;
    for (state, said) in [
        (State::Running, "is already running."),
        (State::Starting, "is already starting."),
        (State::Stopping, "is still stopping. Try again once it has stopped."),
        (State::Busy, "is busy (working). Try again once that's done."),
    ] {
        engine.live()[0].state = state;
        assert_eq!(engine.start_outcome(0, None).err(), Some(format!("{name} {said}")));
    }
}

#[cfg(windows)]
#[test]
fn the_stop_button_stops_a_server_that_answers_or_is_still_starting() {
    // It answers, so it is stopped, with the countdown the pop-up was answered with.
    let (addr, heard) = slow_console(std::env::temp_dir().join(format!("eng122-answers-{}", std::process::id())), 0);
    let (root, _, engine, _, child) = empty_run("eng122-answers", addr.port());
    engine.config().stop_countdown = false;
    engine.config().skip_countdown_if_empty = false;
    engine.live()[0].state = State::Running;
    engine.stop_by_user(0, 30, "", After::Nothing);
    assert!(within(Duration::from_secs(20), || engine.counting_down(0)));
    assert_eq!(lock(&heard).iter().filter(|h| *h == "Heartbeat").count(), 1);
    engine.cancel_countdown(0);
    assert!(within(Duration::from_secs(10), || engine.state_of(0) == Some(State::Running)));
    assert!(lock(&engine.no_rcon).is_none() && !ended(child));
    fs::remove_dir_all(root).unwrap();
    // One still starting isn't asked, and goes straight away.
    let (root, _, engine, _, child) = empty_run("eng122-button-starting", 1);
    engine.live()[0].state = State::Starting;
    engine.stop_by_user(0, 30, "", After::Nothing);
    assert!(
        within(Duration::from_secs(10), || noted(&engine, "Server killed") == 1),
        "{:?}",
        engine.live()[0].log
    );
    assert!(lock(&engine.no_rcon).is_none() && ends(child));
    engine.live()[0].state = State::Stopped;
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn a_stop_while_the_start_is_prepared_cancels_the_start() {
    // A stop, which has the server stopping, or a force stop, which leaves its token set.
    for forced in [false, true] {
        let (root, server) = startable(&format!("eng122-start-cancelled-{forced}"));
        let server = Server {
            endpoint: "a".into(),
            lock_ini: true,
            ..server
        };
        RUN_INSTEAD.set([Some(r"C:\Windows\System32\hostname.exe"), None]);
        let engine = Engine::new(
            Config {
                servers: vec![server.clone()],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        {
            let mut live = engine.live();
            live[0].state = if forced { State::Starting } else { State::Stopping };
            live[0].launching = true;
            live[0].cancel = Arc::new(AtomicBool::new(forced));
        }
        assert_eq!(engine.launch(0, &server, false), Ok(()), "no failure, as it was asked for");
        {
            let live = engine.live();
            assert_eq!(
                (live[0].state, live[0].launching, live[0].process.is_none(), live[0].started),
                (State::Stopped, false, true, None)
            );
            assert!(live[0].applied_line.is_empty(), "nothing is kept of the run");
        }
        assert_eq!((noted(&engine, "Start cancelled"), noted(&engine, "Starting:")), (1, 0));
        let ini = server.ini_dir().join("GameUserSettings.ini");
        assert!(
            !fs::metadata(&ini).unwrap().permissions().readonly(),
            "its settings files are let go again"
        );
        let _ = fs::remove_dir_all(root);
    }
}

#[test]
fn a_planned_restart_puts_in_a_reset_after_the_games_last_write() {
    let (root, mut server) = startable_alone("reset-restart", "a");
    server.restart_update = false;
    let file = "GameUserSettings.ini";
    let before = "[ServerSettings]\r\nXPMultiplier=2.5\r\nbHasSavedGame=False\r\n";
    fs::create_dir_all(server.ini_dir()).unwrap();
    let path = server.ini_dir().join(file);
    fs::write(&path, before).unwrap();
    let mine = crate::ini::remove_key(before, "ServerSettings", "XPMultiplier").0;
    let guard = crate::ini_guard::capture(&server, file, &mine, Some(before.as_bytes())).unwrap();
    server.pending_files.push([file.into(), mine]);
    server.ini_guards.insert(file.into(), guard);
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            ..Config::default()
        },
        false,
    );
    engine.use_test_settings_target(&root.join("config.json"));
    fs::write(&path, before.replace("False", "True").replace("2.5", "2.500000")).unwrap();
    let run = engine.live()[0].run_generation;
    // The empty program can't run, which is as far as a start gets here: the files are written before it.
    engine.after_stop(0, &server, After::Scheduled, Local::now().date_naive(), Some(run));
    let tried = || engine.live()[0].last_failure.is_some();
    assert!(within(Duration::from_secs(10), tried), "{:?}", engine.live()[0].log);
    let text = fs::read_to_string(&path).unwrap();
    assert_eq!(crate::ini::get(&text, "ServerSettings", "XPMultiplier"), None, "{text}");
    assert_eq!(crate::ini::get(&text, "ServerSettings", "bHasSavedGame").as_deref(), Some("True"));
    assert!(engine.server(0).unwrap().pending_files.is_empty());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_start_kept_back_by_a_waiting_edit_has_one_row_that_names_the_file_until_the_edit_is_gone() {
    let (root, mut server) = startable_alone("waiting-conflict", "a");
    server.restart_update = false;
    let file = "Game.ini";
    let before = "[Mode]\r\nRate=1\r\n";
    fs::create_dir_all(server.ini_dir()).unwrap();
    let path = server.ini_dir().join(file);
    fs::write(&path, before).unwrap();
    let mine = before.replace("=1", "=2");
    let guard = crate::ini_guard::capture(&server, file, &mine, Some(before.as_bytes())).unwrap();
    server.pending_files.push([file.into(), mine]);
    server.ini_guards.insert(file.into(), guard);
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            ..Config::default()
        },
        false,
    );
    engine.use_test_settings_target(&root.join("config.json"));
    let rows = || {
        let config = engine.config().clone();
        let live = engine.live();
        crate::checks::issues_at(&config, &live, Instant::now())
            .into_iter()
            .filter(|row| row.id.starts_with("waiting-conflict"))
            .collect::<Vec<_>>()
    };
    let restart = || {
        let run = engine.live()[0].run_generation;
        engine.after_stop(0, &server, After::Scheduled, Local::now().date_naive(), Some(run));
        let tried = || engine.live()[0].last_failure.is_some();
        assert!(within(Duration::from_secs(10), tried), "{:?}", engine.live()[0].log);
    };
    let changed = before.replace("=1", "=3");
    fs::write(&path, &changed).unwrap();
    assert!(rows().is_empty(), "nothing has been kept back yet");
    restart();
    assert_eq!(engine.state_of(0), Some(State::Stopped));
    assert_eq!(fs::read_to_string(&path).unwrap(), changed);
    let shown = rows();
    assert_eq!(shown.len(), 1, "{:?}", engine.live()[0].log);
    assert!(shown[0].text.contains("Game.ini changed after you edited it"), "{}", shown[0].text);
    assert_eq!(shown[0].fix, Some(crate::checks::Fix::OpenWaiting("a".into())));
    {
        let notices = lock(&engine.notices);
        let told: Vec<_> = notices.list().iter().filter(|n| n.text.contains("Game.ini: ")).collect();
        assert!(told.len() == 1 && told[0].text.ends_with("then make it again."), "{told:?}");
        assert!(!notices.unread_bad(), "the row is the one red count");
    }
    {
        let mut config = engine.config();
        config.servers[0].pending_files.clear();
        config.servers[0].ini_guards.clear();
    }
    assert!(rows().is_empty(), "the edit is gone, so nothing is in the way");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_restart_waits_for_the_server_to_be_seen_stopped() {
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                name: "Island".into(),
                endpoint: "island".into(),
                ..Server::default()
            }],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    {
        let mut live = engine.live();
        // Still preparing to launch, which a stop can only wait out.
        live[0].state = State::Starting;
        live[0].launching = true;
    }
    engine.stop(0, 0, "", After::Restart);
    // Past the fixed pause after a stop.
    thread::sleep(Duration::from_millis(6500));
    {
        let mut live = engine.live();
        live[0].launching = false;
        live[0].state = State::Stopped;
    }
    assert!(engine.restart_under_way(), "stopped, with what follows not begun yet");
    let deadline = Instant::now() + Duration::from_secs(5);
    let tried = || lock(&engine.notices).list().iter().any(|n| n.text.starts_with("Didn't start"));
    while !tried() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    assert!(tried(), "the restart was dropped: {:?}", engine.live()[0].log);
    assert!(
        within(Duration::from_secs(5), || !engine.restart_under_way()),
        "it was given up, so nothing waits for it"
    );
}

#[test]
fn a_restart_given_up_after_its_place_shifted_holds_up_nothing() {
    let named = |id: &str| Server {
        name: id.into(),
        endpoint: id.into(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![named("first"), named("island")],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    {
        let mut live = engine.live();
        live[1].state = State::Starting;
        live[1].launching = true;
    }
    engine.stop(1, 0, "", After::Restart);
    thread::sleep(Duration::from_millis(6500));
    {
        let mut live = engine.live();
        live[1].launching = false;
        live[1].state = State::Stopped;
    }
    assert!(within(Duration::from_secs(5), || engine.live()[1].after_stop));
    {
        let mut config = engine.config();
        let mut live = engine.live();
        config.servers.remove(0);
        live.remove(0);
    }
    // Generous limits: the give-up runs on engine threads that a loaded full-suite run can delay past 10 s.
    assert!(within(Duration::from_secs(30), || lock(&engine.notices)
        .list()
        .iter()
        .any(|n| n.text.starts_with("Didn't start"))));
    assert!(
        within(Duration::from_secs(15), || !engine.restart_under_way()),
        "{:?}",
        engine.live()[0].stop_after.is_some()
    );
}

#[test]
fn work_after_a_stop_never_begins_while_settings_are_written_or_zipped() {
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                endpoint: "a".into(),
                ..Server::default()
            }],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.live()[0].writing_settings = true;
    assert!(!engine.hold_run(0, "a", None));
    engine.live()[0].writing_settings = false;
    engine.live()[0].settings_zip = true;
    assert!(!engine.hold_run(0, "a", None));
    engine.live()[0].settings_zip = false;
    assert!(engine.hold_run(0, "a", None));
}

#[test]
fn a_force_stop_releases_the_old_dynamic_refresh() {
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                endpoint: "a".into(),
                ..Server::default()
            }],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.live()[0].state = State::Running;
    engine.live()[0].dynamic_refreshing = true;
    engine.kill(0);
    assert!(!engine.live()[0].dynamic_refreshing, "its owner can't release it any more");
}

#[test]
fn update_on_restart_switched_off_during_the_countdown_is_respected() {
    let server = Server {
        endpoint: "a".into(),
        restart_enabled: true,
        restart_update: true,
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                restart_update: false,
                ..server.clone()
            }],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.after_stop(0, &server, After::Scheduled, Local::now().date_naive(), None);
    assert_eq!(engine.queued(), 0, "no update is queued");
}

#[cfg(windows)]
#[test]
fn a_full_log_another_program_holds_is_copied_aside_and_emptied() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = std::env::temp_dir().join(format!("hub-eng114-{}", crate::config::new_id()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hub.log");
    fs::write(&path, vec![b'x'; LOG_FILE_LIMIT as usize + 1]).unwrap();
    // As a log viewer holds it: others may read and write, but not rename it.
    let _viewer = OpenOptions::new().read(true).share_mode(3).open(&path).unwrap();
    let mut file = None;
    for line in ["one\n", "two\n", "three\n"] {
        write_log_text(&mut file, &dir, line);
    }
    assert!(
        fs::metadata(&path).unwrap().len() < 100,
        "hub.log grows without limit: {}",
        fs::metadata(&path).unwrap().len()
    );
    assert!(fs::read_to_string(&path).unwrap().ends_with("three\n"));
    let kept: Vec<u64> = fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .filter(|f| f.file_name().to_string_lossy().starts_with("hub_"))
        .map(|f| f.metadata().unwrap().len())
        .collect();
    assert!(kept.len() == 1 && kept[0] > LOG_FILE_LIMIT, "{kept:?}");
    drop(file);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_sibling_being_settings_zipped_is_named() {
    let (root, a) = startable_alone("eng115", "a");
    let b = Server {
        name: "Twin".into(),
        endpoint: "b".into(),
        ..a.clone()
    };
    let engine = Engine::new(
        Config {
            servers: vec![a, b],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.live()[1].settings_zip = true;
    let why = engine.hold_sharing(0).unwrap_err();
    assert!(why.contains("Twin's settings backup"), "{why}");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn mod_import_refuses_running_or_unnamed_servers_before_copying() {
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                endpoint: "a".into(),
                ..Server::default()
            }],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.live()[0].state = State::Running;
    let error = engine.import_mod_files("a", PathBuf::new(), vec![], false).unwrap_err();
    assert!(error.contains("Stop the server"), "{error}");
    assert_eq!(
        engine.import_mod_files("", PathBuf::new(), vec![], false).unwrap_err(),
        LIST_CHANGED
    );
    assert_eq!(engine.mod_import_progress("a"), None);
}

#[test]
fn stops_and_starts_the_app_asked_for_add_no_notices() {
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                name: "Island".into(),
                endpoint: "a".into(),
                ..Server::default()
            }],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let server = engine.server(0).unwrap();
    engine.alert(&server, Alert::Stopped, None, Tone::Info);
    engine.alert(&server, Alert::Running, None, Tone::Info);
    assert_eq!(lock(&engine.notices).unread(), 0, "eleven nightly restarts would leave 22 of them");
    engine.alert(&server, Alert::NotResponding, None, Tone::Leave);
    assert_eq!(lock(&engine.notices).unread(), 1);
}

#[test]
fn a_new_day_is_marked_in_the_console_and_chat() {
    let mut live = Live::default();
    live.note("one");
    live.chat("hi".into());
    assert_eq!((live.log.len(), live.chat.len()), (1, 1));
    let yesterday = Local::now().date_naive().pred_opt();
    live.noted_on = [yesterday; 2];
    live.note("two");
    live.note("three");
    live.chat("there".into());
    let today = Local::now().format("%a %d %b").to_string();
    assert_eq!((live.log.len(), live.chat.len()), (4, 3));
    assert!(live.log[1].contains(&today) && live.chat[1].contains(&today), "{:?}", live.log);
    // The limits still hold.
    for n in 0..LOG_LINES + 10 {
        live.noted_on = [yesterday; 2];
        live.note(n.to_string());
        live.chat(n.to_string());
    }
    assert_eq!((live.log.len(), live.chat.len()), (LOG_LINES, CHAT_LINES));
}

#[test]
fn console_and_chat_bound_retained_bytes_at_utf8_boundaries() {
    let mut live = Live::default();
    let oversized = "🐾".repeat(DISPLAY_LINE_BYTES * 2);
    live.note(oversized.clone());
    live.chat(oversized.clone());
    for line in [&live.log[0], &live.chat[0]] {
        assert!(line.ends_with("[truncated]"));
        assert!(line.capacity() <= DISPLAY_LINE_BYTES);
    }
    #[cfg(feature = "desktop")]
    {
        let mut remote = vec![String::new(); LOG_LINES];
        remote.push(oversized);
        live.show_host_log(remote);
        assert_eq!(live.log.len(), LOG_LINES);
        assert!(live.log.back().unwrap().capacity() <= DISPLAY_LINE_BYTES);
    }
}

#[test]
fn a_message_with_line_breaks_stays_one_log_line() {
    let line = log_line(
        LogLevel::Warning,
        "My\nServer",
        "first\r\nsecond\n2026-11-20 01:37:13 [Error][app] faked\rlast\n",
    );
    assert_eq!(line.matches('\n').count(), 1, "{line:?}");
    assert!(
        line.ends_with("[Warning][My Server] first | second | 2026-11-20 01:37:13 [Error][app] faked | last\n"),
        "{line:?}"
    );
}

#[test]
fn log_times_say_their_offset() {
    let line = log_line(LogLevel::Info, "app", "text");
    let offset = Local::now().format("%:z ").to_string();
    assert!(line["2026-11-20 01:37:13".len()..].starts_with(&offset), "{line}");
}

#[test]
fn a_restarts_pause_outlasts_its_countdown_and_names_its_reason() {
    let server = Server {
        endpoint: "a".into(),
        auto_start: true,
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![
                server.clone(),
                Server {
                    endpoint: "b".into(),
                    ..server
                },
            ],
            no_save: true,
            stop_countdown: true,
            ..Config::default()
        },
        false,
    );
    engine.live()[0].state = State::Running;
    engine.live()[1].state = State::Running;
    engine.stop(0, 30, "for a test", After::Restart);
    engine.stop(1, 30, "for a test", After::Nothing);
    let left = engine.live()[0]
        .auto_start_paused_until
        .unwrap()
        .saturating_duration_since(Instant::now());
    assert!(
        left > Duration::from_secs(30 * 60) + waits().save_journal_wait + GRACEFUL_TIMEOUT,
        "keep running would start it ahead of its restart: {left:?}"
    );
    let said = |i: usize, text: &str| engine.live()[i].log.iter().any(|line| line.contains(text));
    assert!(said(0, "Restarting for a test") && !said(0, "Keep running is paused"));
    assert!(said(1, "Keep running is paused") && !said(1, "Restarting"));
    engine.kill(0);
    engine.kill(1);
}

#[test]
fn what_a_stop_did_reaches_hub_log() {
    let name = format!("eng226-{}", crate::config::new_id());
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                name: name.clone(),
                endpoint: "a".into(),
                ..Server::default()
            }],
            no_save: true,
            stop_countdown: false,
            ..Config::default()
        },
        false,
    );
    engine.live()[0].state = State::Running;
    engine.stop(0, 5, "for a test", After::Restart);
    let logged = |text: &str| {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            flush_app_log();
            let log = fs::read_to_string(app_log_path()).unwrap_or_default();
            let found = log.lines().any(|line| line.contains(&format!("[{name}]")) && line.contains(text));
            if found || Instant::now() > deadline {
                return found;
            }
            thread::sleep(Duration::from_millis(50));
        }
    };
    assert!(logged("Restarting for a test"), "why it went down");
    assert!(logged("Skipping the countdown"));
    engine.kill(0);
    assert!(logged("No server process was running to end"), "how it ended");
}

#[test]
fn a_whole_settings_file_is_not_written_while_the_server_is_launching() {
    let (root, server) = startable_alone("pri409", "a");
    let engine = Engine::new(
        Config {
            servers: vec![server],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.live()[0].state = State::Starting;
    engine.live()[0].launching = true;
    assert!(engine.hold_for_settings(0, "a").is_err(), "the start is writing the same file");
    engine.live()[0].launching = false;
    let (held, running) = engine.hold_for_settings(0, "a").unwrap();
    assert!(running);
    engine.release_settings(&held);
    let _ = fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn one_unreadable_backup_folder_or_unknown_run_does_not_stop_every_prune() {
    let (root, a) = startable_alone("pri504-a", "a");
    let (b_root, b) = startable_alone("pri504-b", "b");
    let (c_root, c) = startable_alone("pri504-c", "c");
    let gone = b_root.join("gone");
    fs::create_dir_all(&gone).unwrap();
    let link = b_root.join("link");
    assert!(crate::paths::junction(&link, &gone));
    fs::remove_dir(&gone).unwrap();
    fs::create_dir_all(a.backups_dir()).unwrap();
    let b = Server {
        backup_dir: link.join("sub").display().to_string(),
        ..b
    };
    let engine = Engine::new(
        Config {
            servers: vec![a.clone(), b.clone(), c.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    {
        let mut live = engine.live();
        live[2].state = State::Running;
        live[2].run_binds = Some(launch::Effective {
            guessed: true,
            ..launch::effective(&c)
        });
    }
    assert_eq!(engine.shares_backups(0, &a), None);
    assert_eq!(engine.settings_keep(0, &a), a.settings_keep_setting());
    // A shared folder is still found, by the planned folder of a run that can't be checked too.
    engine.config().servers[2].backup_dir = a.backups_dir().parent().unwrap().display().to_string();
    let sharing = engine.server(2).unwrap();
    let a = Server {
        backup_dir: sharing.backup_dir.clone(),
        ..a
    };
    engine.config().servers[0].backup_dir = a.backup_dir.clone();
    assert_eq!(engine.shares_backups(0, &a).as_deref(), Some("c"));
    let _ = fs::remove_dir(link);
    for root in [root, b_root, c_root] {
        let _ = fs::remove_dir_all(root);
    }
}

/// A startable server of its own, with its ports, cluster and INI kept apart from other tests'.
fn startable_alone(name: &str, id: &str) -> (PathBuf, Server) {
    let (root, server) = startable(name);
    let cluster_dir = format!("{}\\cluster", server.folder);
    (
        root,
        Server {
            name: id.into(),
            endpoint: id.into(),
            port: spare_port(),
            rcon_enabled: false,
            cluster_dir,
            ..server
        },
    )
}

#[test]
fn a_start_waits_for_the_backup_holding_its_files() {
    let (root, server) = startable_alone("eng101", "a");
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let (held, wait) = std::sync::mpsc::channel();
    let backup = thread::spawn(move || {
        let files = Engine::backup_file_claim(&server).unwrap();
        held.send(()).unwrap();
        thread::sleep(Duration::from_secs(1));
        drop(files);
    });
    wait.recv().unwrap();
    let began = Instant::now();
    // The empty program can't run, which is as far as a start gets here.
    let error = engine.start(0, None).unwrap_err();
    assert!(!error.contains("using that folder"), "refused by its own backup: {error}");
    assert!(
        began.elapsed() >= Duration::from_millis(800),
        "the backup was still reading the files as the start prepared them"
    );
    backup.join().unwrap();
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_start_called_off_while_it_waits_never_starts() {
    let (root, server) = startable_alone("eng101-off", "a");
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let _files = Engine::backup_file_claim(&server).unwrap();
    let starter = {
        let engine = engine.clone();
        thread::spawn(move || engine.start(0, None))
    };
    thread::sleep(Duration::from_millis(500));
    engine.kill(0);
    let error = starter.join().unwrap().unwrap_err();
    assert!(error.contains("called off"), "{error}");
    assert_eq!(engine.state_of(0), Some(State::Stopped));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_move_holding_the_files_still_keeps_a_start_out() {
    let (root, server) = startable_alone("eng101-move", "a");
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let files = FileClaim::take(&[Path::new(&server.folder)]).unwrap();
    assert!(engine.start(0, None).unwrap_err().contains("using that folder"));
    assert!(Engine::backup_file_claim(&server).is_err(), "nor may a backup read what is moving");
    drop(files);
    let backup = Engine::backup_file_claim(&server).unwrap();
    assert!(
        FileClaim::take(&[&server.saves_dir()]).is_err(),
        "and nothing is moved or restored under a backup"
    );
    drop(backup);
    FileClaim::take(&[&server.saves_dir()]).unwrap();
    let _ = fs::remove_dir_all(root);
}

#[test]
fn servers_under_one_parent_can_all_start_at_once() {
    let parent = std::env::temp_dir().join(format!("hub-eng102-{}", std::process::id()));
    let _ = fs::remove_dir_all(&parent);
    let servers: Vec<Server> = (0..8)
        .map(|i| {
            let server = Server {
                name: format!("s{i}"),
                endpoint: format!("s{i}"),
                folder: parent.join(format!("s{i}")).display().to_string(),
                port: spare_port(),
                rcon_enabled: false,
                firewall_rule: false,
                lock_ini: false,
                ..Server::default()
            };
            fs::create_dir_all(server.ini_dir()).unwrap();
            fs::create_dir_all(server.win64()).unwrap();
            fs::write(server.server_exe(), "").unwrap();
            server
        })
        .collect();
    {
        // All held at the same moment, with no wait to hide a clash over the parent's clusters folder.
        let held: Vec<_> = servers
            .iter()
            .map(|server| {
                let (writes, others) = start_folders(server);
                FileClaim::start(&writes, &others, Duration::ZERO, |_| Ok(()))
            })
            .collect();
        assert!(
            held.iter().all(Result::is_ok),
            "{:?}",
            held.iter().filter_map(|claim| claim.as_ref().err()).collect::<Vec<_>>()
        );
        for server in &servers {
            assert!(
                FileClaim::take(&[Path::new(&server.folder)]).is_err(),
                "a start holds its files against a move"
            );
        }
        assert!(FileClaim::take(&[&parent.join("clusters")]).is_err());
    }
    let engine = Engine::new(
        Config {
            servers: servers.clone(),
            one_start_at_a_time: false, // Concurrent launches exercise shared parent folder claims.
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let gate = Arc::new(std::sync::Barrier::new(servers.len()));
    let starts: Vec<_> = (0..servers.len())
        .map(|i| {
            let (engine, gate) = (engine.clone(), gate.clone());
            thread::spawn(move || {
                gate.wait();
                // The empty program can't run, which is as far as a start gets here.
                engine.start(i, None).unwrap_err()
            })
        })
        .collect();
    let refused: Vec<String> = starts
        .into_iter()
        .map(|start| start.join().unwrap())
        .filter(|error| !error.contains("Could not start the server"))
        .collect();
    assert!(refused.is_empty(), "{refused:?}");
    let _ = fs::remove_dir_all(parent);
}

#[test]
fn an_api_update_that_cant_be_installed_still_starts_the_server_again() {
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                name: "Island".into(),
                endpoint: "island".into(),
                ..Server::default()
            }],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let server = engine.server(0).unwrap();
    engine.live()[0].backing_up = true;
    engine.after_stop(0, &server, After::ApiUpdateRestart, Local::now().date_naive(), Some(0));
    let notices = lock(&engine.notices);
    assert!(
        notices.list().iter().any(|n| n.text.starts_with("Didn't start")),
        "the start itself was tried (and refused, as nothing is installed): {:?}",
        notices.list()
    );
}

#[test]
fn backups_sharing_a_cluster_folder_run_side_by_side() {
    let root = TestDir::new("hub-eng117");
    let server = |id: &str| Server {
        endpoint: id.into(),
        folder: root.join(id).display().to_string(),
        include_cluster: true,
        cluster_id: "C1".into(),
        cluster_dir: root.join("shared").display().to_string(),
        ..Server::default()
    };
    let _a = Engine::backup_file_claim(&server("a")).unwrap();
    let b = Engine::backup_file_claim(&server("b"));
    assert!(b.is_ok(), "{:?}", b.err());
}

#[test]
fn a_timed_backup_that_loses_its_files_tries_again_within_minutes() {
    use crate::notices::Tone;
    let (root, server) = startable_alone("dif103", "a");
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let _files = FileClaim::take(&[Path::new(&server.folder)]).unwrap();
    let bad = || lock(&engine.notices).list().iter().filter(|n| n.tone == Tone::Bad).count();
    let period = Duration::from_secs(u64::from(server.backup_period()) * 60);
    for missed in [false, false, true] {
        // As the schedule does: the timer moves on a whole period before the backup begins.
        engine.live()[0].next_backup = Some(Instant::now() + period);
        if missed {
            engine.live()[0].backup_warning_at = Some(Instant::now());
        }
        engine.backup_as(0, Some("a"), BackupKind::Timed).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let waits = || engine.live()[0].next_backup.unwrap().saturating_duration_since(Instant::now());
        while waits() > BACKUP_RETRY && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(waits() <= BACKUP_RETRY, "it waits {:?}", waits());
        if missed {
            while bad() == 0 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(bad(), 1, "missed for a while, it says so");
        } else {
            assert_eq!(bad(), 0, "nothing is wrong yet");
        }
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn profiles_on_one_install_are_named_when_the_app_opens() {
    let (root, a) = startable_alone("dif104", "a");
    let (other_root, c) = startable_alone("dif104-other", "c");
    let b = Server {
        name: "b".into(),
        endpoint: "b".into(),
        folder: format!("{}{}.", a.folder, std::path::MAIN_SEPARATOR),
        ..a.clone()
    };
    let engine = Engine::new(
        Config {
            servers: vec![a, b, c],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.warn_shared_settings();
    let notices = lock(&engine.notices);
    let texts: Vec<_> = notices.list().iter().map(|n| n.text.as_str()).collect();
    assert!(texts.len() == 1 && texts[0].contains("a and b"), "{texts:?}");
    let _ = fs::remove_dir_all(root);
    let _ = fs::remove_dir_all(other_root);
}

#[cfg(windows)]
#[test]
fn a_backup_or_cluster_folder_that_cant_be_checked_never_stops_a_start() {
    let (root, server) = startable_alone("dif108", "a");
    let gone = root.join("gone");
    fs::create_dir_all(&gone).unwrap();
    let link = root.join("link");
    assert!(crate::paths::junction(&link, &gone));
    fs::remove_dir(&gone).unwrap();
    let bad = link.join("sub").display().to_string();
    let server = Server {
        backup_dir: bad.clone(),
        cluster_dir: bad,
        ..server
    };
    let engine = Engine::new(
        Config {
            servers: vec![server],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let error = engine.start(0, None).unwrap_err();
    assert!(!error.contains("can't be checked"), "{error}");
    let _ = fs::remove_dir(link);
    let _ = fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn a_server_cant_be_copied_from_a_folder_it_sits_in() {
    let inside = |outer: &str, inner: &str| contains_folder(Path::new(outer), Path::new(inner));
    assert!(inside(r"C:\Servers\One", r"c:/servers/one"));
    assert!(inside(r"C:\Servers", r"C:\Servers\One"));
    assert!(!inside(r"C:\Servers\One", r"C:\Servers\Two"));
    assert!(!inside(r"C:\Servers\One", r"C:\Servers\One Copy"));
}

#[test]
fn a_waiting_update_goes_first_when_the_server_auto_updates() {
    let server = Server {
        auto_update: true,
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![server],
            ..Config::default()
        },
        false,
    );
    engine.live()[0].update_available = true;
    assert!(engine.start_updated(0, None).is_ok());
    assert!(engine.start_updated(0, None).is_ok());
    assert_eq!(lock(&engine.queue).len(), 1, "pressing Start twice queues it once");
    assert!(matches!(lock(&engine.queue).front(), Some(Queued::UpdateStart(0, _))));
}

#[test]
fn steam_branch_engine_adopted_branch_does_not_queue_an_update_on_start() {
    let temp = std::env::temp_dir().join(format!("hub-steam-branch-adopted-{}", std::process::id()));
    let records = temp.join("steamapps");
    fs::create_dir_all(&records).unwrap();
    fs::write(
        records.join("appmanifest_2430930.acf"),
        include_str!("../../tests/fixtures/steam-branches/older.acf"),
    )
    .unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                folder: temp.display().to_string(),
                auto_update: true,
                ..Server::default()
            }],
            update_on_start_all: true,
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.live()[0].update_available = true;
    let _ = engine.start_updated(0, None);
    let queued = !lock(&engine.queue).is_empty();
    fs::remove_dir_all(temp).unwrap();
    assert!(!queued);
}

#[cfg(windows)]
#[test]
fn steam_branch_engine_false_noop_is_reported_once_and_does_not_requeue() {
    let (root, _, server, engine) = update_run(
        "steam-branch-false-noop",
        "echo Success! App '2430930' already up to date.\r\n",
        |config| {
            config.shared_cache = false;
            config.servers[0].auto_update = true;
        },
    );
    let records = Path::new(&server.folder).join("steamapps");
    fs::create_dir_all(&records).unwrap();
    fs::write(
        records.join("appmanifest_2430930.acf"),
        include_str!("../../tests/fixtures/steam-branches/clean.acf").replace("26749470", "26749469"),
    )
    .unwrap();
    let appinfo = root.join("appinfo.vdf");
    fs::write(&appinfo, include_str!("../../tests/fixtures/steam-branches/appinfo.vdf")).unwrap();
    fs::write(
        &engine.config().steamcmd_path,
        format!(
            "@echo off\r\nif \"%~1\"==\"+login\" (type \"{}\" & exit /b 0)\r\necho Success! App '2430930' already up to date.\r\n",
            appinfo.display()
        ),
    )
    .unwrap();
    *lock(&engine.latest_build) = Some((Instant::now(), Some("26749470".into())));
    assert!(engine.update_blocking(0, &server, false), "the original install can still start");
    let failed = engine.live()[0].update_failed;
    engine.live()[0].update_available = true;
    let _ = engine.start_updated(0, None);
    let queued = !lock(&engine.queue).is_empty();
    let notices = notices_of(&engine)
        .into_iter()
        .filter(|(_, text)| text.contains("already up to date"))
        .count();
    fs::remove_dir_all(root).unwrap();
    assert!(failed);
    assert!(!queued);
    assert_eq!(notices, 1);
}

#[test]
fn nothing_is_written_without_an_install_folder() {
    let engine = Engine::new(
        Config {
            servers: vec![Server::default()],
            ..Config::default()
        },
        false,
    );
    assert!(!engine.has_folder(&engine.server(0).unwrap()));
    engine.install_api(0);
    assert!(engine.change_ban(0, "1", true).is_err());
    assert!(!std::path::Path::new("ShooterGame").exists());
}

#[test]
fn the_next_timed_backup_follows_the_newest_backup() {
    use chrono::TimeDelta;
    let now = Local::now();
    let hour = Duration::from_secs(3600);
    assert_eq!(backup_wait(None, now, hour), hour, "no backup yet: a period from now");
    assert_eq!(
        backup_wait(Some(now - TimeDelta::minutes(20)), now, hour),
        Duration::from_secs(40 * 60)
    );
    assert_eq!(
        backup_wait(Some(now - TimeDelta::hours(5)), now, hour),
        Duration::ZERO,
        "overdue: at once"
    );
    assert_eq!(
        backup_wait(Some(now + TimeDelta::minutes(5)), now, hour),
        hour,
        "a backup dated ahead of the clock"
    );
}

/// A console that records every command and answers it, writing the world on SaveWorld. Its
/// first connection answers the login and one command, then goes silent with the socket open.
fn fake_console(world: PathBuf, write_after: Duration) -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let heard = Arc::new(Mutex::new(Vec::new()));
    let log = heard.clone();
    thread::spawn(move || {
        for (n, stream) in listener.incoming().enumerate() {
            let Ok(mut stream) = stream else { continue };
            let (world, log) = (world.clone(), log.clone());
            thread::spawn(move || {
                for answered in 0.. {
                    if n == 0 && answered == 2 {
                        thread::sleep(Duration::from_secs(30));
                        return;
                    }
                    let Ok((id, kind, body)) = read_rcon_frame(&mut stream, |size| (size as i32).clamp(10, 4096) as usize) else {
                        return;
                    };
                    let body = String::from_utf8_lossy(&body).into_owned();
                    let reply = if kind == 3 {
                        crate::rcon::packet(id, 2, "")
                    } else {
                        if body == "SaveWorld" {
                            let world = world.clone();
                            // Answered first and written later, as a game may do; a gone folder is ignored.
                            thread::spawn(move || {
                                thread::sleep(write_after);
                                let _ = fs::write(&world, "saved");
                            });
                        }
                        lock(&log).push(body);
                        crate::rcon::packet(id, 0, "ok")
                    };
                    if stream.write_all(&reply).is_err() {
                        return;
                    }
                }
            });
        }
    });
    (addr, heard)
}

// Linux has no process handle until PR 5, so a running server's console is only reachable on Windows here.
#[cfg(windows)]
#[test]
fn a_ban_the_server_was_told_but_did_not_confirm_says_it_was_sent() {
    let root = TestDir::new("hub-ban-unconfirmed");
    let mut server = Server {
        folder: root.to_string_lossy().into_owned(),
        endpoint: "test".into(),
        map: "TheIsland_WP".into(),
        rcon_enabled: true,
        rcon_password: "pw".into(),
        ..Server::default()
    };
    fs::create_dir_all(server.saves_dir()).unwrap();
    // The console answers the ban but never writes it to the ban list, so it can't be confirmed.
    let (addr, heard) = fake_console(server.saves_dir().join("TheIsland_WP.ark"), Duration::ZERO);
    server.rcon_port = addr.port();
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let id = "0123456789abcdef0123456789abcdef";
    {
        let mut live = engine.live();
        let entry = &mut live[0];
        entry.state = State::Running;
        entry.process = Some(Process::open_or_watch(std::process::id()).unwrap());
        entry.run_binds = Some(launch::effective(&server));
        entry.run_password = Some(server.rcon_password.clone());
        entry.run_world = Some(server.saves_dir().join("TheIsland_WP.ark"));
        entry.players.push(Player {
            name: "Local fixture".into(),
            id: id.into(),
            profile: String::new(),
        });
    }
    let failure = engine
        .change_ban_told(0, Some("test"), id, true, false)
        .expect_err("an unconfirmed ban is refused");
    assert!(failure.sent, "the server was told: {}", failure.why);
    assert!(lock(&heard).iter().any(|command| command == &format!("BanPlayer {id}")));
    // An offline ban is only a file edit, so a refusal there was never sent.
    let offline = engine
        .change_ban_told(0, Some("other"), id, true, false)
        .expect_err("a moved list is refused");
    assert!(!offline.sent);
}

#[cfg(windows)]
fn fixture_run(engine: &Engine, server: &Server, state: State) -> ActiveRun {
    let mut live = engine.live();
    let entry = &mut live[0];
    entry.state = state;
    entry.process = Some(Process::open_or_watch(std::process::id()).unwrap());
    entry.run_binds = Some(launch::effective(server));
    entry.run_password = Some(server.rcon_password.clone());
    entry.run_world = Some(server.saves_dir().join(format!("{}.ark", server.map)));
    entry.players.push(Player {
        name: "fixture".into(),
        id: "1".into(),
        profile: String::new(),
    });
    ActiveRun::capture(0, server, entry)
}

fn read_rcon_frame(socket: &mut impl std::io::Read, size_of: impl FnOnce(u32) -> usize) -> io::Result<(i32, i32, Vec<u8>)> {
    let mut size = [0; 4];
    socket.read_exact(&mut size)?;
    let mut frame = vec![0; size_of(u32::from_le_bytes(size))];
    socket.read_exact(&mut frame)?;
    let id = i32::from_le_bytes(frame[..4].try_into().unwrap());
    let kind = i32::from_le_bytes(frame[4..8].try_into().unwrap());
    let body = frame[8..frame.len() - 2].to_vec();
    Ok((id, kind, body))
}

#[cfg(windows)]
fn read_test_rcon(socket: &mut std::net::TcpStream) -> (i32, String) {
    let (id, _, body) = crate::rcon::read_packet(socket).unwrap();
    (id, body)
}

#[cfg(windows)]
#[test]
fn active_run_heartbeat_cannot_inherit_the_full_command_timeout() {
    use std::io::Read;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let server = Server {
        endpoint: "heartbeat".into(),
        rcon_enabled: true,
        rcon_port: listener.local_addr().unwrap().port(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let run = fixture_run(&engine, &server, State::Running);
    let console = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(12))).unwrap();
        let (login, _) = read_test_rcon(&mut stream);
        stream.write_all(&crate::rcon::packet(login, 2, "")).unwrap();
        let (id, command) = read_test_rcon(&mut stream);
        assert_eq!(command, "Heartbeat");
        stream.write_all(&crate::rcon::packet(id, 0, "ok")[..2]).unwrap();
        let _ = stream.read(&mut [0]); // Wait until the caller gives up or the fixture budget expires.
    });
    let began = Instant::now();
    assert!(engine.rcon_on(&run, "Heartbeat").is_err());
    assert!(began.elapsed() < Duration::from_secs(9), "health check used the command timeout");
    console.join().unwrap();
}

#[cfg(windows)]
#[test]
fn every_running_server_is_asked_to_save_as_the_session_ends() {
    let root = TestDir::new("hub-save-session");
    let server = |name: &str| Server {
        endpoint: name.into(),
        folder: root.join(name).to_string_lossy().into_owned(),
        map: "TheIsland_WP".into(),
        rcon_enabled: true,
        rcon_password: "pw".into(),
        ..Server::default()
    };
    let (mut up, down) = (server("up"), server("down"));
    fs::create_dir_all(up.saves_dir()).unwrap();
    let world = up.saves_dir().join("TheIsland_WP.ark");
    let (addr, heard) = fake_console(world.clone(), Duration::from_millis(300));
    up.rcon_port = addr.port();
    let engine = Engine::new(
        Config {
            servers: vec![up.clone(), down],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    fixture_run(&engine, &up, State::Running);
    let saves = engine.save_all_worlds();
    assert!(
        saves
            .recv_timeout(Duration::from_secs(30))
            .is_err_and(|e| e == std::sync::mpsc::RecvTimeoutError::Disconnected),
        "it ends with the last save"
    );
    assert!(world.is_file(), "and not before the world is written");
    assert_eq!(
        *lock(&heard),
        ["SaveWorld"],
        "once, and never a stop: running servers are left as a close leaves them"
    );
    assert_eq!(engine.state_of(0), Some(State::Running));
    // With nothing running there is nothing to wait for.
    engine.live()[0].state = State::Stopped;
    assert!(engine
        .save_all_worlds()
        .recv_timeout(Duration::from_secs(5))
        .is_err_and(|e| e == std::sync::mpsc::RecvTimeoutError::Disconnected));
}

#[test]
fn notices_are_kept_in_a_file_that_is_read_before_it_is_written() {
    use crate::notices::Tone;
    let root = TestDir::new("hub-notices");
    let file = root.join("notices.json");
    let first = Engine::new(
        Config {
            no_save: true,
            ..Config::default()
        },
        false,
    );
    first.keep_notices(file.clone());
    within(Duration::from_secs(10), || lock(&first.notices_file).is_some());
    first.notify_unlogged(None, Tone::Bad, "Crashed at 03:12");
    within(Duration::from_secs(10), || {
        fs::read_to_string(&file).is_ok_and(|text| text.contains("03:12"))
    });
    assert!(file.is_file(), "the folder is made too");
    drop(first);

    // Said before the list is back: neither is lost, and the file isn't written over meanwhile.
    let second = Engine::new(
        Config {
            no_save: true,
            ..Config::default()
        },
        false,
    );
    second.notify_unlogged(None, Tone::Info, "This start");
    assert!(
        second.save_notices().is_ok() && fs::read_to_string(&file).unwrap().contains("03:12"),
        "not until the earlier ones are back"
    );
    second.keep_notices(file.clone());
    within(Duration::from_secs(10), || lock(&second.notices).list().len() == 2);
    let texts: Vec<String> = lock(&second.notices).list().iter().map(|n| n.text.clone()).collect();
    assert_eq!(texts, ["This start", "Crashed at 03:12"]);
    within(Duration::from_secs(10), || lock(&second.notices_file).is_some());
    lock(&second.notices).clear();
    within(Duration::from_secs(10), || fs::read_to_string(&file).is_ok_and(|text| text == "[]"));
    assert_eq!(fs::read_to_string(&file).unwrap(), "[]", "clearing is kept too");
}

#[test]
fn notices_are_kept_aside_when_unparseable_or_oversized() {
    for original in [b"[broken".to_vec(), vec![b'x'; crate::notices::MOST_FILE as usize + 1]] {
        let root = TestDir::new("hub-unparseable-notices");
        let file = root.join("notices.json");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, &original).unwrap();
        let engine = Engine::new(
            Config {
                no_save: true,
                ..Config::default()
            },
            false,
        );
        let began = Instant::now();
        let ready = engine.keep_notices(file.clone());
        assert!(began.elapsed() < Duration::from_secs(1), "start-up waits for none of it");
        ready.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_unread_notices_were_kept(&engine, &file, &original);
    }
}

fn assert_unread_notices_were_kept(engine: &Engine, file: &Path, original: &[u8]) {
    use crate::notices::Tone;
    let saved = fs::read_dir(file.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.file_name().unwrap().to_string_lossy().starts_with("notices.json.unreadable-"))
        .expect("the original file was kept aside");
    assert!(fs::read(&saved).unwrap() == original, "the original bytes are intact");
    assert!(lock(&engine.notices)
        .list()
        .iter()
        .any(|n| n.tone == Tone::Bad && n.text.contains(&saved.display().to_string())));
    engine.notify_unlogged(None, Tone::Good, "A new notice");
    engine.save_notices().unwrap();
    assert!(fs::read_to_string(file).unwrap().contains("A new notice"));
    assert!(fs::read(saved).unwrap() == original);
}

#[cfg(windows)]
#[test]
fn notices_are_kept_aside_when_unreadable() {
    use std::os::windows::fs::OpenOptionsExt;
    let root = TestDir::new("hub-unreadable-notices");
    let file = root.join("notices.json");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let original = b"[]";
    fs::write(&file, original).unwrap();
    // FILE_SHARE_DELETE permits a rename, while FILE_SHARE_READ is absent.
    let held = OpenOptions::new().read(true).share_mode(4).open(&file).unwrap();
    assert!(fs::read(&file).is_err());
    let engine = Engine::new(Config::default(), false);
    engine.keep_notices(file.clone()).recv_timeout(Duration::from_secs(10)).unwrap();
    drop(held);
    assert_unread_notices_were_kept(&engine, &file, original);
}

#[cfg(windows)]
#[test]
fn notices_are_never_written_when_the_original_cant_be_moved_aside() {
    use std::os::windows::fs::OpenOptionsExt;
    let root = TestDir::new("hub-locked-notices");
    let file = root.join("notices.json");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let original = b"[]";
    fs::write(&file, original).unwrap();
    let held = OpenOptions::new().read(true).share_mode(0).open(&file).unwrap();
    let engine = Engine::new(Config::default(), false);
    engine.keep_notices(file.clone()).recv_timeout(Duration::from_secs(10)).unwrap();
    drop(held);
    engine.notify_unlogged(None, crate::notices::Tone::Info, "A new notice");
    engine.save_notices().unwrap();
    assert_eq!(fs::read(&file).unwrap(), original);
    assert!(lock(&engine.notices)
        .list()
        .iter()
        .any(|n| n.tone == crate::notices::Tone::Bad && n.text.contains("this run")));
}

#[test]
fn failure_notices_follow_the_endpoint_and_clear_after_recovery() {
    let engine = Engine::new(
        Config {
            servers: vec![
                Server {
                    endpoint: "first".into(),
                    name: "First".into(),
                    ..Server::default()
                },
                Server {
                    endpoint: "second".into(),
                    name: "Second".into(),
                    ..Server::default()
                },
            ],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.fail_once("first", "test failure", "Something failed");
    let key = lock(&engine.notices).keys().next().expect("the failure has a key").to_owned();
    let seen = lock(&engine.notices).seen();
    {
        let mut config = engine.config();
        let mut live = engine.live();
        config.servers.swap(0, 1);
        live.swap(0, 1);
    }
    engine.fail_once("first", "test failure", "Something else failed");
    engine.worked("second", "test failure");
    assert_eq!(lock(&engine.notices).seen(), seen);
    assert_eq!(lock(&engine.notices).list()[0].endpoint, "first");
    assert_eq!(engine.live()[1].log.len(), 1);
    assert_eq!(lock(&engine.toasts).len(), 1);
    engine.fail_once("second", "test failure", "Second server failed");
    engine.worked("first", "test failure");
    assert_eq!(lock(&engine.notices).list().len(), 1);
    assert_eq!(lock(&engine.notices).list()[0].endpoint, "second");
    engine.fail_once("first", "test failure", "Something failed");
    assert_eq!(lock(&engine.notices).list()[0].key, key);
}

#[test]
fn a_profile_isnt_pointed_at_another_servers_install() {
    let root = TestDir::new("hub-u1-point");
    let there = Server {
        folder: root.to_string_lossy().into_owned(),
        ..Server::default()
    };
    fs::create_dir_all(there.win64()).unwrap();
    fs::create_dir_all(there.ini_dir()).unwrap();
    fs::write(there.server_exe(), "").unwrap();
    let ini = there.ini_dir().join("GameUserSettings.ini");
    let mine = Server {
        endpoint: "mine".into(),
        session_name: "Mine".into(),
        rcon_password: "admin".into(),
        server_password: String::new(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![mine],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    for text in [
        "[SessionSettings]\nSessionName=Theirs\n",
        "[ServerSettings]\nServerAdminPassword=theirs\n",
        "[ServerSettings]\nServerPassword=locked\n",
    ] {
        fs::write(&ini, text).unwrap();
        let refused = engine.set_folder("mine", there.folder.clone(), None);
        assert!(refused.is_err_and(|why| why.contains("already holds an ARK server")), "{text}");
        assert!(engine.config().servers[0].folder.is_empty());
    }
    // This server's own files, moved there outside the app.
    fs::write(
        &ini,
        "[SessionSettings]\nSessionName=Mine\n[ServerSettings]\nServerAdminPassword=admin\nServerPassword=\n",
    )
    .unwrap();
    assert_eq!(engine.set_folder("mine", there.folder.clone(), None), Ok(()));
    // Its own folder written another way, after its name was changed here: there is nothing to replace.
    engine.config().servers[0].session_name = "Renamed".into();
    assert_eq!(engine.set_folder("mine", format!("{}\\", there.folder), None), Ok(()));
    // And one with no settings yet, which has nothing to replace.
    engine.config().servers[0].folder.clear();
    fs::remove_file(&ini).unwrap();
    assert_eq!(engine.set_folder("mine", there.folder.clone(), None), Ok(()));
}

#[cfg(windows)]
#[test]
fn a_save_can_be_requested_but_is_not_confirmed_until_the_active_world_changes() {
    let root = std::env::temp_dir().join(format!("hub-save-confirm-{}-{:?}", std::process::id(), std::thread::current().id()));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let server = Server {
        endpoint: "test".into(),
        folder: root.to_string_lossy().into_owned(),
        map: "TheIsland_WP".into(),
        rcon_enabled: true,
        rcon_port: listener.local_addr().unwrap().port(),
        rcon_password: "pw".into(),
        ..Server::default()
    };
    fs::create_dir_all(server.saves_dir()).unwrap();
    let world = server.saves_dir().join("TheIsland_WP.ark");
    let console = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let (auth, password) = read_test_rcon(&mut socket);
        assert_eq!(password, "pw");
        socket.write_all(&crate::rcon::packet(auth, 2, "")).unwrap();
        let (command, body) = read_test_rcon(&mut socket);
        assert_eq!(body, "SaveWorld");
        socket.write_all(&crate::rcon::packet(command, 0, "ok")).unwrap();
    });
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    fixture_run(&engine, &server, State::Running);
    engine.config().servers[0].map = "NextMap".into();
    let run = engine.active_run(0, "test").unwrap();
    let (finished, confirmed) = mpsc::channel();
    assert!(engine.submit_world_save(run, move |result| finished.send(result).unwrap()).is_ok());
    assert_eq!(confirmed.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert!(!world.exists());
    let same_run = engine.active_run(0, "test").unwrap();
    assert!(engine
        .submit_world_save(same_run, |_| panic!("a duplicate must not start another monitor"))
        .is_err_and(|error| error.contains("already waiting for confirmation")));
    fs::write(&world, b"saved").unwrap();
    assert_eq!(confirmed.recv_timeout(Duration::from_secs(3)), Ok(Ok(())));
    console.join().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn active_rcon_checks_the_same_run_again_after_authentication() {
    use std::io::Read;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = Server {
        endpoint: "test".into(),
        rcon_enabled: true,
        rcon_port: port,
        rcon_password: "active".into(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    fixture_run(&engine, &server, State::Running);
    engine.config().servers[0].rcon_password = "future".into();
    let run = engine.active_run(0, "test").unwrap();
    let (seen, authenticated) = mpsc::channel();
    let (resume, released) = mpsc::channel();
    let console = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let (auth, password) = read_test_rcon(&mut socket);
        assert_eq!(password, "active", "must use this run's password");
        seen.send(()).unwrap();
        released.recv_timeout(Duration::from_secs(3)).unwrap();
        socket.write_all(&crate::rcon::packet(auth, 2, "")).unwrap();
        assert_eq!(socket.read(&mut [0; 1]).unwrap(), 0, "no command reached the old connection");
    });
    let command = {
        let engine = engine.clone();
        thread::spawn(move || engine.rcon_on(&run, "ListPlayers"))
    };
    authenticated.recv_timeout(Duration::from_secs(3)).unwrap();
    engine.live()[0].run_generation += 1;
    resume.send(()).unwrap();
    assert!(command.join().unwrap().is_err());
    console.join().unwrap();
}

#[cfg(windows)]
#[test]
fn an_online_ban_does_not_reach_a_replaced_run() {
    use std::io::Read;
    let root = std::env::temp_dir().join(format!("hub-ban-run-{}-{:?}", std::process::id(), std::thread::current().id()));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let server = Server {
        folder: root.to_string_lossy().into_owned(),
        endpoint: "test".into(),
        rcon_enabled: true,
        rcon_port: listener.local_addr().unwrap().port(),
        rcon_password: "pw".into(),
        ..Server::default()
    };
    fs::create_dir_all(server.win64()).unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    fixture_run(&engine, &server, State::Running);
    let id = "0123456789abcdef0123456789abcdef";
    engine.live()[0].players.push(Player {
        name: "Local fixture".into(),
        id: id.into(),
        profile: String::new(),
    });
    let (login, seen) = mpsc::channel();
    let (resume, released) = mpsc::channel();
    let console = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let (auth, _) = read_test_rcon(&mut socket);
        login.send(()).unwrap();
        released.recv_timeout(Duration::from_secs(3)).unwrap();
        socket.write_all(&crate::rcon::packet(auth, 2, "")).unwrap();
        assert_eq!(socket.read(&mut [0; 1]).unwrap(), 0, "no ban reached the old connection");
    });
    let worker = engine.clone();
    let ban = thread::spawn(move || worker.change_ban_checked(0, Some("test"), id, true, false));
    seen.recv_timeout(Duration::from_secs(3)).unwrap();
    engine.live()[0].run_generation += 1;
    resume.send(()).unwrap();
    let result = ban.join().unwrap();
    console.join().unwrap();
    assert!(result.is_err_and(|error| error.contains("run ended or changed")));
    assert!(!server.ban_list().exists());
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn a_stop_after_a_quiet_countdown_reaches_the_server_past_a_stale_kept_link() {
    let root = TestDir::new("hub-stale-rcon");
    let mut server = Server {
        folder: root.to_string_lossy().into_owned(),
        map: "TheIsland_WP".into(),
        rcon_enabled: true,
        rcon_password: "pw".into(),
        ..Server::default()
    };
    fs::create_dir_all(server.saves_dir()).unwrap();
    let (addr, heard) = fake_console(server.saves_dir().join("TheIsland_WP.ark"), Duration::ZERO);
    server.rcon_port = addr.port();
    // The link the countdown left idle: it logged in and answered once, and is no longer served.
    let mut stale = Rcon::connect(addr, "pw").unwrap();
    stale.command("ListPlayers").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            ..Config::default()
        },
        false,
    );
    let run = fixture_run(&engine, &server, State::Stopping);
    lock(&engine.rcon_links).insert((addr, "pw".into()), Arc::new(Mutex::new(stale)));
    let began = Instant::now();
    assert!(engine.save_and_exit(&run, &server, |entry| entry.state == State::Stopping).is_ok());
    assert!(began.elapsed() < Duration::from_secs(5), "took {:?}", began.elapsed());
    let heard = lock(&heard).clone();
    let at = |command: &str| heard.iter().position(|h| h == command);
    assert!(
        at("SaveWorld").is_some() && at("SaveWorld") < at("DoExit"),
        "SaveWorld, then DoExit: {heard:?}"
    );
    assert!(
        engine.live()[0].log.iter().any(|line| line.contains("World saved in")),
        "the save was confirmed"
    );
}

#[test]
fn a_connection_whose_answer_was_cut_off_is_not_kept() {
    use std::io::Read;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buffer = [0u8; 64];
        let _ = stream.read(&mut buffer);
        stream.write_all(&crate::rcon::packet(195_936_478, 2, "")).unwrap();
        let _ = stream.read(&mut buffer);
        // A full packet, then nothing: the end can't be confirmed, and more may still come.
        stream.write_all(&crate::rcon::packet(195_936_479, 0, &"a".repeat(4086))).unwrap();
        thread::sleep(Duration::from_secs(2));
    });
    let root = TestDir::new("hub-net14");
    let server = Server {
        folder: root.to_string_lossy().into_owned(),
        rcon_enabled: true,
        rcon_password: "pw".into(),
        rcon_port: addr.port(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            ..Config::default()
        },
        false,
    );
    let answer = engine.rcon_checked(&server, "ListPlayers").unwrap();
    assert!(!answer.complete);
    assert!(
        lock(&engine.rcon_links).is_empty(),
        "the rest of that answer would be read as the next command's"
    );
}

#[test]
fn the_console_is_reached_where_the_launch_options_put_it() {
    let root = std::env::temp_dir().join(format!("hub-ops02-{}", std::process::id()));
    let mut server = Server {
        folder: root.to_string_lossy().into_owned(),
        map: "TheIsland_WP".into(),
        rcon_enabled: true,
        rcon_password: "pw".into(),
        ..Server::default()
    };
    fs::create_dir_all(server.saves_dir()).unwrap();
    let (addr, heard) = fake_console(server.saves_dir().join("TheIsland_WP.ark"), Duration::ZERO);
    // Nothing listens on the profile's own console port; the launch options moved the console.
    let unused = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    server.rcon_port = unused;
    server.extra_args = format!("?MaxPlayers=10?RCONPort={}", addr.port());
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            ..Config::default()
        },
        false,
    );
    assert!(engine.rcon(&server, "ListPlayers").is_ok());
    assert!(lock(&heard).iter().any(|h| h == "ListPlayers"));
    // A run keeps the console it was started with after the settings change, only while it runs.
    let run = launch::effective(&server);
    let changed = Server {
        extra_args: String::new(),
        ..server.clone()
    };
    assert_eq!(launched_binds(Some(&run), true, &changed).rcon_port, addr.port());
    assert_eq!(launched_binds(Some(&run), false, &changed).rcon_port, unused);
    let off = Server {
        extra_args: "?RCONEnabled=False".into(),
        ..server.clone()
    };
    assert!(engine.rcon(&off, "ListPlayers").is_err(), "switched off in the launch options");
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn legacy_console_commands_do_not_use_the_next_starts_password() {
    let (root, server) = startable("legacy-console-password");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let server = Server {
        endpoint: "fixture".into(),
        rcon_enabled: true,
        rcon_port: listener.local_addr().unwrap().port(),
        rcon_password: "next-start".into(),
        ..server
    };
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    {
        let mut live = engine.live();
        live[0].state = State::Running;
        live[0].process = Some(Process::open(std::process::id()).unwrap());
        live[0].run_binds = Some(launch::effective(&server));
    }
    assert!(engine.rcon(&server, "ListPlayers").unwrap_err().contains("password is unavailable"));
    assert!(engine.rcon(&server, "Heartbeat").unwrap_err().contains("password is unavailable"));
    assert_eq!(listener.accept().unwrap_err().kind(), io::ErrorKind::WouldBlock);
    engine.live()[0].run_password = Some("active-run".into());
    assert_eq!(engine.console_login(&server).unwrap().1, "active-run");
    {
        let mut live = engine.live();
        live[0].state = State::Stopped;
        live[0].process = None;
    }
    assert_eq!(engine.console_login(&server).unwrap().1, "next-start");
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn back_up_now_asks_a_running_game_to_save_and_backs_up_whether_it_does_or_not() {
    // Written a moment after the answer, and never.
    for (n, write_after) in [Duration::from_millis(100), Duration::from_secs(60)].into_iter().enumerate() {
        let root = std::env::temp_dir().join(format!("hub-save-backup-{n}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let backups = root.join("backups");
        let mut server = Server {
            endpoint: "a".into(),
            folder: root.join("server").to_string_lossy().into_owned(),
            backup_dir: backups.to_string_lossy().into_owned(),
            map: "TheIsland_WP".into(),
            rcon_enabled: true,
            rcon_password: "pw".into(),
            ..Server::default()
        };
        fs::create_dir_all(server.saves_dir()).unwrap();
        let world = server.saves_dir().join("TheIsland_WP.ark");
        fs::write(&world, "before").unwrap();
        let (addr, heard) = fake_console(world.clone(), write_after);
        server.rcon_port = addr.port();
        Rcon::connect(addr, "pw").unwrap().command("ListPlayers").unwrap();
        let engine = Engine::new(
            Config {
                servers: vec![server.clone()],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        fixture_run(&engine, &server, State::Running);
        engine.live()[0].applied_line = "TheIsland_WP?listen".into();
        engine.backup_now(0, true);
        assert!(
            within(Duration::from_secs(30), || !engine.live()[0].backing_up),
            "the wait for the save is bounded"
        );
        assert!(
            lock(&heard).iter().any(|h| h == "SaveWorld"),
            "the game is asked to save first: {:?}",
            lock(&heard)
        );
        let (zip, _) = backup::list(&server.backups_dir())
            .pop()
            .unwrap_or_else(|| panic!("a backup is made either way: {:?}", lock(&engine.toasts)));
        let mut archive = zip::ZipArchive::new(fs::File::open(zip).unwrap()).unwrap();
        let mut text = String::new();
        io::Read::read_to_string(&mut archive.by_name("TheIsland_WP.ark").unwrap(), &mut text).unwrap();
        assert_eq!(text, if n == 0 { "saved" } else { "before" });
        let said: Vec<String> = lock(&engine.toasts).iter().map(|toast| toast.text.clone()).collect();
        assert_eq!(
            said.iter().any(|text| text.contains("not confirmed") && text.contains("last save")),
            n == 1,
            "{said:?}"
        );
        engine.live()[0].process = None;
        let _ = fs::remove_dir_all(root);
    }
}

#[cfg(windows)]
#[test]
fn a_backup_whose_game_couldnt_be_asked_to_save_says_that() {
    let root = TestDir::new("hub-fr10");
    let server = Server {
        endpoint: "a".into(),
        folder: root.to_string_lossy().into_owned(),
        rcon_enabled: true,
        rcon_port: spare_port(),
        rcon_password: "x".into(),
        ..Server::default()
    };
    fs::create_dir_all(server.saves_dir()).unwrap();
    fs::write(server.saves_dir().join(format!("{}.ark", server.map)), "world").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    fixture_run(&engine, &server, State::Running);
    engine.live()[0].applied_line = format!("{}?listen", server.map);
    engine.backup_now(0, true);
    assert!(within(Duration::from_secs(30), || !engine.live()[0].backing_up));
    let log = engine.live()[0].log.clone();
    assert!(
        log.iter()
            .any(|line| line.contains("couldn't be asked to save") && line.contains("last save")),
        "{log:?}"
    );
    assert!(!log.iter().any(|line| line.contains("(0 s)")), "{log:?}");
    engine.live()[0].process = None;
}

#[cfg(windows)]
#[test]
fn a_server_gone_during_the_save_ends_the_wait_and_gets_no_exit() {
    let root = TestDir::new("hub-gone-save");
    let mut server = Server {
        folder: root.to_string_lossy().into_owned(),
        map: "TheIsland_WP".into(),
        rcon_enabled: true,
        rcon_password: "pw".into(),
        ..Server::default()
    };
    fs::create_dir_all(server.saves_dir()).unwrap();
    // The save leaves a journal, so only the state change can end the wait.
    fs::write(server.saves_dir().join("TheIsland_WP.ark-journal"), "x").unwrap();
    let (addr, heard) = fake_console(server.saves_dir().join("TheIsland_WP.ark"), Duration::ZERO);
    server.rcon_port = addr.port();
    Rcon::connect(addr, "pw").unwrap().command("ListPlayers").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            ..Config::default()
        },
        false,
    );
    let run = fixture_run(&engine, &server, State::Stopping);
    let stopper = {
        let (engine, server) = (engine.clone(), server.clone());
        thread::spawn(move || engine.save_and_exit(&run, &server, |entry| entry.state == State::Stopping))
    };
    let sent = Instant::now();
    while !lock(&heard).iter().any(|h| h == "SaveWorld") {
        assert!(sent.elapsed() < Duration::from_secs(2), "SaveWorld never came");
        thread::sleep(Duration::from_millis(20));
    }
    engine.live()[0].state = State::Stopped;
    let gone = Instant::now();
    assert!(stopper.join().unwrap().is_ok());
    assert!(gone.elapsed() < Duration::from_secs(1), "took {:?}", gone.elapsed());
    let heard = lock(&heard).clone();
    assert!(!heard.iter().any(|h| h == "DoExit" || h.contains("Shutting down")), "{heard:?}");
}

#[test]
fn a_finished_backup_look_reaches_its_server_wherever_it_moved_and_a_dropped_one_nobody() {
    let target = |map: &str| (map.to_string(), PathBuf::from("b"));
    let (first, second) = (next_scan_token(), next_scan_token());
    let mut live = vec![
        Live::default(),
        Live {
            backup_scan: Some(first),
            ..Live::default()
        },
    ];
    // The server before it was removed while the look was out, so it moved up.
    live.remove(0);
    assert!(deliver_backup_scan(&mut live, first, (target("Map"), None)));
    assert_eq!(live[0].backup_scan, None, "no longer stuck waiting");
    assert_eq!(live[0].backup_scanned.as_ref().map(|(t, _)| t.clone()), Some(target("Map")));
    // Its map changed while a second look was out, so a third one took over; the late one counts for nothing.
    live[0].backup_scanned = None;
    live[0].backup_scan = Some(next_scan_token());
    assert!(!deliver_backup_scan(&mut live, second, (target("Old"), None)));
    assert!(
        live[0].backup_scan.is_some() && live[0].backup_scanned.is_none(),
        "the new look still stands"
    );
}

#[test]
fn a_timed_backup_due_in_the_start_grace_waits_for_its_end() {
    assert_eq!(
        backup_grace_wait(Some(Duration::from_secs(60))),
        Some(Duration::from_secs(14 * 60)),
        "at the end of the grace, not an interval on"
    );
    assert_eq!(backup_grace_wait(Some(Duration::ZERO)), Some(BACKUP_AFTER_START));
    assert_eq!(backup_grace_wait(Some(BACKUP_AFTER_START)), None);
    assert_eq!(backup_grace_wait(None), None, "no start known: taken now");
}

#[cfg(windows)]
#[test]
fn a_failed_shutdown_login_does_not_kill_a_replacement_run() {
    use std::io::Read;
    use std::process::Stdio;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let server = Server {
        endpoint: "test".into(),
        rcon_enabled: true,
        rcon_port: listener.local_addr().unwrap().port(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            allow_force_kill: true,
            no_save: true,
            ..Config::default()
        },
        false,
    );
    // A disposable process stands in for the replacement; the old run may be represented by
    // the same Windows identity to exercise the generation check as well.
    let mut child = process::hidden("cmd.exe")
        .args(["/D", "/C", "pause"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let run = {
        let mut live = engine.live();
        let entry = &mut live[0];
        entry.process = Process::open_or_watch(child.id());
        entry.state = State::Stopping;
        entry.run_binds = Some(launch::effective(&server));
        entry.run_password = Some(server.rcon_password.clone());
        ActiveRun::capture(0, &server, entry)
    };
    let (login, saw_login) = mpsc::channel();
    let (abort_login, abort) = mpsc::channel();
    let console = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut login_header = [0; 4];
        socket.read_exact(&mut login_header).unwrap();
        login.send(()).unwrap();
        abort.recv_timeout(Duration::from_secs(3)).unwrap();
    });
    let stopper = {
        let engine = engine.clone();
        thread::spawn(move || engine.save_and_exit(&run, &server, |l| l.state == State::Stopping))
    };
    saw_login.recv_timeout(Duration::from_secs(3)).unwrap();
    engine.live()[0].run_generation += 1;
    abort_login.send(()).unwrap();
    console.join().unwrap();
    let stopped = stopper.join().unwrap().is_ok();
    let survived = child.try_wait().unwrap().is_none();
    let _ = child.kill();
    let _ = child.wait();
    assert!(stopped && survived, "a later run was killed after the old login failed");
}

#[cfg(windows)]
#[test]
fn an_answer_before_the_world_is_written_is_not_a_save() {
    let root = TestDir::new("hub-early-ack");
    let mut server = Server {
        folder: root.to_string_lossy().into_owned(),
        map: "TheIsland_WP".into(),
        rcon_enabled: true,
        rcon_password: "pw".into(),
        ..Server::default()
    };
    fs::create_dir_all(server.saves_dir()).unwrap();
    let world = server.saves_dir().join("TheIsland_WP.ark");
    fs::write(&world, "old").unwrap();
    let (addr, _heard) = fake_console(world, Duration::from_secs(1));
    server.rcon_port = addr.port();
    Rcon::connect(addr, "pw").unwrap().command("ListPlayers").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            ..Config::default()
        },
        false,
    );
    let run = fixture_run(&engine, &server, State::Stopping);
    let began = Instant::now();
    assert_eq!(
        engine.save_confirmed(&run, Duration::from_secs(3), true, &|l| l.state == State::Stopping),
        Ok(())
    );
    assert!(
        began.elapsed() >= Duration::from_millis(900),
        "saved before the write: {:?}",
        began.elapsed()
    );
}

#[cfg(windows)]
#[test]
fn a_save_in_two_goes_is_not_done_between_them() {
    let root = TestDir::new("hub-two-writes");
    let mut server = Server {
        folder: root.to_string_lossy().into_owned(),
        map: "TheIsland_WP".into(),
        rcon_enabled: true,
        rcon_password: "pw".into(),
        ..Server::default()
    };
    fs::create_dir_all(server.saves_dir()).unwrap();
    let world = server.saves_dir().join("TheIsland_WP.ark");
    fs::write(&world, "old").unwrap();
    // The look half a second after the command falls between the two.
    let (addr, _heard) = fake_console(world.clone(), Duration::from_millis(350));
    server.rcon_port = addr.port();
    Rcon::connect(addr, "pw").unwrap().command("ListPlayers").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            ..Config::default()
        },
        false,
    );
    let run = fixture_run(&engine, &server, State::Running);
    let game = {
        let world = world.clone();
        thread::spawn(move || {
            assert!(within(Duration::from_secs(5), || fs::read(&world).is_ok_and(|text| text == b"saved")));
            thread::sleep(Duration::from_millis(250));
            let journal = world.with_extension("ark-journal");
            fs::write(&journal, "").unwrap();
            thread::sleep(Duration::from_millis(100));
            fs::write(&world, "whole").unwrap();
            fs::remove_file(&journal).unwrap();
        })
    };
    let saved = engine.save_confirmed(&run, Duration::from_secs(5), false, &|l| l.state == State::Running);
    let text = fs::read(&world).unwrap();
    game.join().unwrap();
    assert_eq!((saved, text.as_slice()), (Ok(()), &b"whole"[..]));
}

/// A save under way may take longer than the wait, and its end is seen only after that wait is over.
#[cfg(windows)]
#[test]
fn a_save_that_ends_after_the_wait_gets_its_second_look() {
    let root = TestDir::new("hub-late-save");
    let server = Server {
        folder: root.to_string_lossy().into_owned(),
        map: "TheIsland_WP".into(),
        ..Server::default()
    };
    fs::create_dir_all(server.saves_dir()).unwrap();
    let world = server.saves_dir().join("TheIsland_WP.ark");
    let journal = world.with_extension("ark-journal");
    fs::write(&world, "old").unwrap();
    let before = world_stamp(&world);
    fs::write(&journal, "").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            ..Config::default()
        },
        false,
    );
    let run = fixture_run(&engine, &server, State::Running);
    let game = thread::spawn(move || {
        thread::sleep(Duration::from_millis(1200));
        fs::write(&world, "whole").unwrap();
        fs::remove_file(&journal).unwrap();
    });
    let saved = engine.wait_for_world(&run, before, Instant::now(), Duration::from_millis(300), &|l| {
        l.state == State::Running
    });
    game.join().unwrap();
    assert_eq!(saved, Ok(()));
}

#[cfg(windows)]
type Heard = Arc<Mutex<Vec<String>>>;

/// A running server backed up every 15 minutes, its world, and the console that hears what it is asked.
#[cfg(windows)]
fn self_saving(root: &TestDir) -> (Server, PathBuf, Arc<Engine>, Heard) {
    let mut server = Server {
        name: "Island".into(),
        endpoint: "a".into(),
        folder: root.to_string_lossy().into_owned(),
        map: "TheIsland_WP".into(),
        rcon_enabled: true,
        rcon_password: "pw".into(),
        backup_minutes: 15,
        ..Server::default()
    };
    fs::create_dir_all(server.saves_dir()).unwrap();
    fs::create_dir_all(server.ini_dir()).unwrap();
    let ini = server.ini_dir().join("GameUserSettings.ini");
    fs::write(ini, "[ServerSettings]\nAutoSavePeriodMinutes=15\n").unwrap();
    let world = server.saves_dir().join("TheIsland_WP.ark");
    fs::write(&world, "old").unwrap();
    let (addr, heard) = fake_console(world.clone(), Duration::from_millis(100));
    server.rcon_port = addr.port();
    let config = Config {
        servers: vec![server.clone()],
        no_save: true,
        ..Config::default()
    };
    let engine = Engine::new(config, false);
    fixture_run(&engine, &server, State::Running);
    let mut live = engine.live();
    live[0].applied_line = launch::arguments(&server);
    live[0].backup_target = Some((server.map.clone(), server.backups_dir()));
    live[0].next_backup = Some(Instant::now() + Duration::from_secs(900));
    drop(live);
    (server, world, engine, heard)
}

/// The world as the game itself saved it at `at`.
#[cfg(windows)]
fn saved_itself(world: &Path, at: SystemTime) {
    fs::write(world, "itself").unwrap();
    fs::File::options().write(true).open(world).unwrap().set_modified(at).unwrap();
}

/// Makes the backup and says how often the game was asked to save for it.
#[cfg(windows)]
fn asked_for(engine: &Arc<Engine>, heard: &Heard, kind: BackupKind) -> usize {
    let asked = || lock(heard).iter().filter(|line| *line == "SaveWorld").count();
    let before = asked();
    engine.backup_as(0, Some("a"), kind).unwrap();
    assert!(within(Duration::from_secs(40), || !engine.live()[0].backing_up));
    asked() - before
}

#[cfg(windows)]
fn world_in(zip: &Path) -> String {
    let mut archive = zip::ZipArchive::new(fs::File::open(zip).unwrap()).unwrap();
    let at = (0..archive.len())
        .find(|at| archive.by_index(*at).unwrap().name().unwrap().ends_with("TheIsland_WP.ark"))
        .unwrap();
    io::read_to_string(archive.by_index(at).unwrap()).unwrap()
}

/// What the game did before a backup.
#[cfg(windows)]
type Before = Box<dyn Fn(&Arc<Engine>, &Path) + Send>;

#[cfg(windows)]
#[test]
fn a_timed_backup_uses_a_save_the_game_just_made_and_no_other() {
    let ago = |secs: u64| SystemTime::now() - Duration::from_secs(secs);
    // `age`: of the save the game made. `follows`: whether the next backup is planned after it.
    let check = |case: &str, kind: BackupKind, age: u64, asks: usize, follows: bool, before: &dyn Fn(&Arc<Engine>, &Path)| {
        let root = TestDir::new("hub-own-save");
        let (server, world, engine, heard) = self_saving(&root);
        engine.live()[0].run_saves().confirm(ago(600), ago(600));
        let began = Instant::now();
        saved_itself(&world, ago(age));
        before(&engine, &world);
        assert_eq!(asked_for(&engine, &heard, kind), asks, "{case}");
        let live = engine.live();
        let said = live[0].log.iter().find(|line| line.contains("ARK had just saved"));
        assert_eq!(said.is_some(), asks == 0, "{case}");
        assert!(
            said.is_none_or(|line| applog::level_of(line) == applog::LogLevel::Info),
            "it is no trouble"
        );
        let zips = zips_in(&server);
        assert_eq!(zips.len(), 1, "{case}");
        if case != "changing" {
            assert_eq!(world_in(&zips[0]), if asks == 0 { "itself" } else { "saved" }, "{case}");
        }
        let next = live[0].next_backup.unwrap();
        let after_save = next.duration_since(began).as_secs_f64() + age as f64;
        assert_eq!((after_save - 930.0).abs() < 0.8, follows, "{case}: {after_save}");
        let left = next.saturating_duration_since(Instant::now()).as_secs();
        assert!(follows || (850..=900).contains(&left), "{case}: {left}");
    };
    thread::scope(|scope| {
        let run = |case: &'static str, kind: BackupKind, age: u64, asks: usize, follows: bool, before: Before| {
            scope.spawn(move || check(case, kind, age, asks, follows, &*before));
        };
        let nothing = || -> Before { Box::new(|_, _| ()) };
        run("just saved", BackupKind::Timed, 35, 0, true, nothing());
        run("too old", BackupKind::Timed, 90, 1, true, nothing());
        run("by hand", BackupKind::Manual, 60, 1, false, nothing());
        run("full", BackupKind::Full, 60, 1, false, nothing());
        let newest = Box::new(move |engine: &Arc<Engine>, world: &Path| {
            let saved = world_stamp(world).unwrap();
            engine.live()[0].run_saves().confirm(saved, saved);
        });
        run("the Hub's own", BackupKind::Timed, 60, 1, false, newest);
        let forgotten = Box::new(move |engine: &Arc<Engine>, _: &Path| {
            engine.live()[0].run_saves().confirm(ago(600), SystemTime::now());
        });
        run("first of the run", BackupKind::Timed, 60, 1, false, forgotten);
        let restarted = Box::new(|engine: &Arc<Engine>, _: &Path| engine.live()[0].run_generation += 1);
        run("restarted since", BackupKind::Timed, 60, 1, false, restarted);
        let ahead = Box::new(move |_: &Arc<Engine>, world: &Path| {
            saved_itself(world, SystemTime::now() + Duration::from_secs(60));
        });
        run("still to come", BackupKind::Timed, 60, 1, false, ahead);
        let gone = Box::new(|_: &Arc<Engine>, world: &Path| fs::remove_file(world).unwrap());
        run("unreadable", BackupKind::Timed, 60, 1, false, gone);
        let journal = Box::new(|_: &Arc<Engine>, world: &Path| {
            let journal = world.with_extension("ark-journal");
            fs::write(&journal, "").unwrap();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(1500));
                fs::remove_file(journal).unwrap();
            });
        });
        run("journal", BackupKind::Timed, 60, 1, false, journal);
        let changing = Box::new(move |_: &Arc<Engine>, world: &Path| {
            let world = world.to_path_buf();
            thread::spawn(move || {
                for n in 0..15 {
                    let _ = fs::File::options()
                        .write(true)
                        .open(&world)
                        .and_then(|file| file.set_modified(ago(59 - n)));
                    thread::sleep(Duration::from_millis(100));
                }
            });
        });
        run("changing", BackupKind::Timed, 60, 1, false, changing);
    });
}

#[cfg(windows)]
#[test]
fn a_run_learns_from_its_first_backup_when_the_game_saves() {
    let root = TestDir::new("hub-own-save-run");
    let (server, world, engine, heard) = self_saving(&root);
    let mut left = Vec::new();
    // The game saved by itself half a minute before each of them. Only the first may not know.
    for (age, asks) in [(30, 1), (0, 0), (0, 0)] {
        thread::sleep(Duration::from_millis(1100));
        saved_itself(&world, SystemTime::now() - Duration::from_secs(age));
        assert_eq!(asked_for(&engine, &heard, BackupKind::Timed), asks);
        left.push(
            engine.live()[0]
                .next_backup
                .unwrap()
                .saturating_duration_since(Instant::now())
                .as_secs(),
        );
    }
    assert!(left[0] <= 900 && left[1..].iter().all(|left| (915..930).contains(left)), "{left:?}");
    assert_eq!(zips_in(&server).len(), 3);
    engine.live()[0].run_generation += 1;
    saved_itself(&world, SystemTime::now());
    assert_eq!(
        asked_for(&engine, &heard, BackupKind::Timed),
        1,
        "another run knows nothing of this one"
    );
}

#[cfg(windows)]
#[test]
fn a_late_save_moves_the_next_backup_once_in_ten_intervals() {
    let root = TestDir::new("hub-own-save-moves");
    let (_server, world, engine, heard) = self_saving(&root);
    let moves = |age: u64| {
        let long_ago = SystemTime::now() - Duration::from_secs(3600);
        engine.live()[0].run_saves().confirm(long_ago, long_ago);
        saved_itself(&world, SystemTime::now() - Duration::from_secs(age));
        assert_eq!(asked_for(&engine, &heard, BackupKind::Timed), usize::from(age >= 90));
        engine.live()[0]
            .next_backup
            .unwrap()
            .saturating_duration_since(Instant::now())
            .as_secs()
    };
    assert!(moves(400) < 600);
    assert!((880..=900).contains(&moves(400)));
    assert!(moves(5) > 905, "a fresh one keeps the rhythm all the same");
    assert!(moves(80) >= 880, "but doesn't bring the next one closer");
}

/// With a save of the game's own at hand or not: one that couldn't begin is tried again in a minute, and one that left a file
/// out warns at once and waits for the time the timer set.
#[cfg(windows)]
#[test]
fn a_backup_that_fails_with_the_games_own_save_is_tried_again_as_any_other() {
    use std::os::windows::fs::OpenOptionsExt;
    let check = |age: u64, blocked: bool| {
        let case = format!("{age} {blocked}");
        let root = TestDir::new("hub-own-save-fails");
        let (mut server, world, engine, heard) = self_saving(&root);
        let folder = root.join("backups");
        if blocked {
            fs::write(&folder, "").unwrap();
        }
        server.backup_dir = folder.to_string_lossy().into_owned();
        engine.config().servers[0].backup_dir.clone_from(&server.backup_dir);
        let profile = server.saves_dir().join("1.arkprofile");
        fs::write(&profile, "player").unwrap();
        let held = (!blocked).then(|| fs::File::options().read(true).share_mode(0).open(&profile).unwrap());
        let planned = Instant::now() + Duration::from_secs(900);
        {
            let mut live = engine.live();
            live[0].backup_target = Some((server.map.clone(), server.backups_dir()));
            live[0].next_backup = Some(planned);
            let long_ago = SystemTime::now() - Duration::from_secs(3600);
            live[0].run_saves().confirm(long_ago, long_ago);
        }
        let whole = || {
            backup::list(&server.backups_dir())
                .iter()
                .filter(|(path, _)| !backup::is_incomplete(path, &server.map))
                .count()
        };
        saved_itself(&world, SystemTime::now() - Duration::from_secs(age));
        let asks = usize::from(!blocked && age >= 90);
        assert_eq!(asked_for(&engine, &heard, BackupKind::Timed), asks, "{case}");
        let next = engine.live()[0].next_backup.unwrap();
        if blocked {
            assert!(next <= Instant::now() + Duration::from_secs(60), "{case}");
        } else {
            assert_eq!(next, planned, "{case}");
        }
        assert_eq!(bad_notices(&engine).len(), usize::from(!blocked), "{case}");
        assert_eq!(whole(), 0, "{case}");
        drop(held);
        if blocked {
            fs::remove_file(&folder).unwrap();
        }
        asked_for(&engine, &heard, BackupKind::Timed);
        assert_eq!(whole(), 1, "{case}");
        assert_ne!(engine.live()[0].next_backup, Some(next), "{case}");
    };
    thread::scope(|scope| {
        for (age, blocked) in [(5, true), (600, true), (5, false), (600, false)] {
            scope.spawn(move || check(age, blocked));
        }
    });
}

/// The looks past the wait are few, so a world file that never settles can't hold up a save or a backup.
#[cfg(windows)]
#[test]
fn a_world_file_that_never_settles_does_not_outlast_the_wait() {
    let root = TestDir::new("hub-restless-save");
    let server = Server {
        folder: root.to_string_lossy().into_owned(),
        map: "TheIsland_WP".into(),
        ..Server::default()
    };
    fs::create_dir_all(server.saves_dir()).unwrap();
    let world = server.saves_dir().join("TheIsland_WP.ark");
    fs::write(&world, "old").unwrap();
    let before = world_stamp(&world);
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            ..Config::default()
        },
        false,
    );
    let run = fixture_run(&engine, &server, State::Running);
    let over = Arc::new(AtomicBool::new(false));
    let game = {
        let over = over.clone();
        thread::spawn(move || {
            // Ends by itself, so a wait without a limit fails the test and doesn't hang it.
            let began = Instant::now();
            while !over.load(Ordering::Relaxed) && began.elapsed() < Duration::from_secs(15) {
                let _ = fs::write(&world, "changing");
                thread::sleep(Duration::from_millis(20));
            }
        })
    };
    let saved = engine.wait_for_world(&run, before, Instant::now(), Duration::from_millis(300), &|l| {
        l.state == State::Running
    });
    over.store(true, Ordering::Relaxed);
    game.join().unwrap();
    assert_eq!(saved, Err(0));
}

#[cfg(windows)]
#[test]
fn save_world_says_saved_only_once_the_world_is_written() {
    let root = TestDir::new("hub-manual-save");
    let mut server = Server {
        folder: root.to_string_lossy().into_owned(),
        map: "TheIsland_WP".into(),
        rcon_enabled: true,
        rcon_password: "pw".into(),
        ..Server::default()
    };
    fs::create_dir_all(server.saves_dir()).unwrap();
    let world = server.saves_dir().join("TheIsland_WP.ark");
    fs::write(&world, "old").unwrap();
    let (addr, _heard) = fake_console(world.clone(), Duration::from_secs(1));
    server.rcon_port = addr.port();
    Rcon::connect(addr, "pw").unwrap().command("ListPlayers").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            ..Config::default()
        },
        false,
    );
    fixture_run(&engine, &server, State::Running);
    engine.save_world(0);
    let saved = || lock(&engine.toasts).iter().any(|t| t.text == "World saved");
    thread::sleep(Duration::from_millis(500));
    assert!(!saved(), "the console answered, but the world isn't written yet");
    assert!(lock(&engine.toasts).iter().any(|t| t.starts_with("Save requested")));
    assert!(within(Duration::from_secs(5), saved));
    assert_eq!(fs::read(&world).unwrap(), b"saved");
}

#[cfg(windows)]
#[test]
fn a_reconnected_server_whose_line_was_guessed_is_never_called_saved() {
    let root = TestDir::new("hub-manual-save-guessed");
    let mut server = Server {
        folder: root.to_string_lossy().into_owned(),
        map: "TheIsland_WP".into(),
        rcon_enabled: true,
        rcon_password: "pw".into(),
        ..Server::default()
    };
    fs::create_dir_all(server.saves_dir()).unwrap();
    let world = server.saves_dir().join("TheIsland_WP.ark");
    fs::write(&world, "old").unwrap();
    let (addr, _heard) = fake_console(world.clone(), Duration::from_millis(200));
    server.rcon_port = addr.port();
    Rcon::connect(addr, "pw").unwrap().command("ListPlayers").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            ..Config::default()
        },
        false,
    );
    fixture_run(&engine, &server, State::Running);
    engine.live()[0].run_binds = Some(launch::Effective {
        guessed: true,
        ..launch::effective(&server)
    });
    engine.save_world(0);
    assert!(
        within(Duration::from_secs(5), || lock(&engine.toasts)
            .iter()
            .any(|t| t.contains("could not be verified"))),
        "{:?}",
        lock(&engine.toasts)
    );
    assert_eq!(fs::read(&world).unwrap(), b"old", "no save was sent to an unverified console");
    assert!(
        !lock(&engine.toasts).iter().any(|t| t.text == "World saved"),
        "a file changing where the world is guessed to be proves nothing"
    );
}

#[cfg(windows)]
#[test]
fn save_world_reaches_a_console_its_launch_options_switch_on() {
    let root = TestDir::new("hub-manual-save-args");
    // The box is unticked, but the launch options switch the console on, as an import can bring.
    let mut server = Server {
        folder: root.to_string_lossy().into_owned(),
        map: "TheIsland_WP".into(),
        rcon_enabled: false,
        extra_args: "-RCONEnabled".into(),
        rcon_password: "pw".into(),
        ..Server::default()
    };
    fs::create_dir_all(server.saves_dir()).unwrap();
    let world = server.saves_dir().join("TheIsland_WP.ark");
    fs::write(&world, "old").unwrap();
    let (addr, _heard) = fake_console(world.clone(), Duration::from_millis(300));
    server.rcon_port = addr.port();
    Rcon::connect(addr, "pw").unwrap().command("ListPlayers").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            ..Config::default()
        },
        false,
    );
    fixture_run(&engine, &server, State::Running);
    engine.save_world(0);
    assert!(
        within(Duration::from_secs(5), || lock(&engine.toasts)
            .iter()
            .any(|t| t.text == "World saved")),
        "{:?}",
        lock(&engine.toasts)
    );
    assert!(!lock(&engine.toasts).iter().any(|t| t.contains("console access is off")));
}

#[cfg(windows)]
#[test]
fn a_save_that_couldnt_be_sent_is_not_waited_for() {
    let root = TestDir::new("hub-unsent-save");
    let server = Server {
        folder: root.to_string_lossy().into_owned(),
        map: "TheIsland_WP".into(),
        ..Server::default()
    };
    fs::create_dir_all(server.saves_dir()).unwrap();
    let server = Server {
        rcon_enabled: false,
        ..server
    };
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            ..Config::default()
        },
        false,
    );
    let run = fixture_run(&engine, &server, State::Stopping);
    // Console access off makes both sends fail at once, so there is no save to wait for.
    let began = Instant::now();
    assert_eq!(
        engine.save_confirmed(&run, Duration::from_secs(3), false, &|l| l.state == State::Stopping),
        Err(None)
    );
    assert!(
        began.elapsed() < Duration::from_secs(1),
        "each backup of it would hold its files that much longer"
    );
}

#[cfg(windows)]
#[test]
fn wipe_keeps_backups_and_scheduled_wipes_move_on() {
    let root = TestDir::new("hub-wipe");
    let server = Server {
        folder: root.to_string_lossy().into_owned(),
        next_wipe: Some("2026-11-04".into()),
        wipe_day: 4,
        wipe_weeks: true,
        wipe_frequency: 2,
        ..Server::default()
    };
    let saves = server.saves_dir();
    fs::create_dir_all(&saves).unwrap();
    let world = saves.join(format!("{}.ark", server.map));
    fs::write(&world, "x").unwrap();
    fs::write(saves.join("Backup.zip"), "x").unwrap();
    let config = Config {
        servers: vec![server],
        ..Config::default()
    };
    let engine = Engine::new(config, false);
    let today = NaiveDate::from_ymd_opt(2026, 11, 4).unwrap();
    engine.wipe_if_due(0, today, "", None);
    assert!(!world.exists());
    assert!(saves.join("Backup.zip").exists());
    assert_eq!(engine.config().servers[0].next_wipe.as_deref(), Some("2026-11-19"));
}

#[test]
fn only_an_enabled_scheduled_restart_wipes_on_the_wipe_day() {
    let root = TestDir::new("hub-wipe-trigger");
    let server = Server {
        folder: root.to_string_lossy().into_owned(),
        next_wipe: Some("2026-11-04".into()),
        ..Server::default()
    };
    let world = server.saves_dir().join(format!("{}.ark", server.map));
    fs::create_dir_all(server.saves_dir()).unwrap();
    fs::write(&world, "world").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            ..Config::default()
        },
        false,
    );
    let today = NaiveDate::from_ymd_opt(2026, 11, 4).unwrap();
    engine.after_stop(0, &server, After::Scheduled, today, None);
    assert!(world.exists(), "scheduled restarts are switched off");
    let enabled = Server {
        restart_enabled: true,
        ..server
    };
    engine.config().servers[0].restart_enabled = true;
    engine.after_stop(0, &enabled, After::Memory, today, None);
    assert!(world.exists(), "a memory restart before the scheduled one");
    assert_eq!(
        engine.config().servers[0].next_wipe.as_deref(),
        Some("2026-11-04"),
        "the wipe still waits"
    );
}

#[test]
fn switching_restarts_off_during_the_countdown_calls_off_the_wipe() {
    let root = TestDir::new("hub-wipe-switched-off");
    // The stop was planned with restarts on; they were switched off while it counted down.
    let planned = Server {
        folder: root.to_string_lossy().into_owned(),
        next_wipe: Some("2026-11-04".into()),
        restart_enabled: true,
        ..Server::default()
    };
    let world = planned.saves_dir().join(format!("{}.ark", planned.map));
    fs::create_dir_all(planned.saves_dir()).unwrap();
    fs::write(&world, "world").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                restart_enabled: false,
                ..planned.clone()
            }],
            ..Config::default()
        },
        false,
    );
    engine.after_stop(0, &planned, After::Scheduled, NaiveDate::from_ymd_opt(2026, 11, 4).unwrap(), None);
    assert!(world.exists());
}

#[test]
fn a_queued_file_check_keeps_its_check_even_when_asked_twice() {
    let mut queue = VecDeque::new();
    assert!(!queue_update(&mut queue, 0, false));
    assert!(queue_update(&mut queue, 0, true), "already waiting");
    assert!(queue_update(&mut queue, 0, false), "a plain update doesn't undo the check");
    assert!(matches!(queue.front(), Some(Queued::Update(0, true))));
    assert_eq!(queue.len(), 1);
}

#[test]
fn a_countdown_follows_the_clock_not_the_loops() {
    let start = Instant::now();
    let end = start + Duration::from_secs(60);
    assert_eq!(seconds_until(end, start), 60);
    assert_eq!(seconds_until(end, start + Duration::from_millis(1500)), 59, "rounded up");
    assert_eq!(
        seconds_until(end, start + Duration::from_secs(45)),
        15,
        "time spent talking to the console counts"
    );
    assert_eq!(seconds_until(end, end + Duration::from_secs(3)), 0);
}

#[cfg(windows)]
#[test]
fn force_stopping_all_calls_off_what_was_lined_up() {
    let (root, mut server, engine, _, child) = empty_run("force-stop-all", 0);
    server.skip_multi = true;
    {
        let mut config = engine.config();
        config.servers[0] = server;
        config.servers.push(Server::default());
    }
    engine.live().push(Live::default());
    lock(&engine.queue).extend([Queued::Start(0), Queued::Restart(1), Queued::UpdateStart(1, 0)]);
    lock(&engine.pending_restarts).push(1);
    engine.live()[1].bulk_restart = Some(BulkRestart::new(false));
    engine.kill_all();
    assert!(ends(child), "Force stop all also kills servers skipped by routine bulk actions");
    assert_eq!(engine.queued(), 0);
    assert!(lock(&engine.pending_restarts).is_empty());
    assert!(engine.live()[1].bulk_restart.is_none());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_backup_in_progress_stops_folder_work_and_holds_are_all_or_none() {
    let engine = Engine::new(
        Config {
            servers: vec![Server::default(); 2],
            ..Config::default()
        },
        false,
    );
    engine.live()[1].backing_up = true;
    assert!(!engine.hold_if_stopped(1), "a backup is reading the files");
    assert!(!engine.hold_all(&[0, 1]));
    assert_eq!(engine.state_of(0), Some(State::Stopped), "none was held");
    engine.live()[1].backing_up = false;
    assert!(engine.hold_all(&[0, 1]));
    assert_eq!(engine.state_of(1), Some(State::Busy));
    engine.release_all(&[0, 1]);
    assert_eq!(engine.state_of(1), Some(State::Stopped));
}

#[test]
fn moving_a_folder_holds_every_server_with_files_in_it() {
    let root = "C:/hub-move-hold-test";
    let server = |name: &str, folder: String| Server {
        name: name.into(),
        folder,
        ..Server::default()
    };
    let mut peer = server("peer", format!("{root}/two"));
    peer.cluster_dir = format!("{root}/one/clusters");
    let others = [server("one", format!("{root}/one")), peer, server("far", "C:/elsewhere".into())];
    let engine = Engine::new(
        Config {
            servers: others.to_vec(),
            ..Config::default()
        },
        false,
    );
    engine.live()[1].state = State::Running;
    assert!(
        engine.move_folder(0, "C:/hub-move-hold-test-new").is_err(),
        "a running server keeps its cluster data in the folder"
    );
    assert_eq!(engine.state_of(0), Some(State::Stopped));
    assert_eq!(engine.state_of(2), Some(State::Stopped));
    engine.live()[1].state = State::Stopped;
    assert!(engine.move_folder(0, "relative").is_err(), "everything is given back");
    assert!(engine.live().iter().all(|l| l.state == State::Stopped));
}

#[test]
fn a_wipe_needs_a_backup_of_everything_it_deletes() {
    let root = TestDir::new("hub-wipe-players");
    let server = Server {
        folder: root.to_string_lossy().into_owned(),
        ..Server::default()
    };
    let saves = server.saves_dir();
    fs::create_dir_all(&saves).unwrap();
    fs::write(saves.join("123.arkprofile"), "x").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server],
            ..Config::default()
        },
        false,
    );
    assert!(
        engine.wipe_now(0).is_err(),
        "player files with no world can't be backed up, so they stay"
    );
    assert!(saves.join("123.arkprofile").exists());
    fs::remove_file(saves.join("123.arkprofile")).unwrap();
    assert!(engine.wipe_now(0).is_ok(), "nothing to wipe");
}

#[cfg(windows)]
#[test]
fn a_wipe_keeps_the_settings_and_player_backups() {
    let root = TestDir::new("hub-wipe-keeps-backups");
    let server = Server {
        folder: root.to_string_lossy().into_owned(),
        ..Server::default()
    };
    let saves = server.saves_dir();
    fs::create_dir_all(saves.join(backup::SETTINGS_FOLDER)).unwrap();
    fs::create_dir_all(saves.join(backup::PLAYER_FOLDER)).unwrap();
    let world = saves.join(format!("{}.ark", server.map));
    fs::write(&world, "world").unwrap();
    fs::write(saves.join("123.arkprofile"), "x").unwrap();
    fs::write(saves.join(backup::SETTINGS_FOLDER).join("x.zip"), "s").unwrap();
    fs::write(saves.join(backup::PLAYER_FOLDER).join("y.zip"), "p").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server],
            ..Config::default()
        },
        false,
    );
    assert_eq!(engine.wipe_now(0), Ok(()));
    assert!(!world.exists() && !saves.join("123.arkprofile").exists(), "the world is gone");
    assert!(saves.join(backup::SETTINGS_FOLDER).join("x.zip").exists(), "settings backups stay");
    assert!(saves.join(backup::PLAYER_FOLDER).join("y.zip").exists(), "player backups stay");
}

#[cfg(windows)]
#[test]
fn a_wipe_keeps_every_archive_the_backup_left_out() {
    let root = TestDir::new("hub-wipe-archives");
    let server = Server {
        folder: root.to_string_lossy().into_owned(),
        ..Server::default()
    };
    let saves = server.saves_dir();
    fs::create_dir_all(saves.join("Manual")).unwrap();
    let world = saves.join(format!("{}.ark", server.map));
    fs::write(&world, "world").unwrap();
    fs::write(saves.join("Upper.ZIP"), "a").unwrap();
    fs::write(saves.join("Manual").join("old.zip"), "b").unwrap();
    fs::write(saves.join("Manual").join("notes.txt"), "c").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server],
            ..Config::default()
        },
        false,
    );
    assert_eq!(engine.wipe_now(0), Ok(()));
    assert!(
        !world.exists() && !saves.join("Manual").join("notes.txt").exists(),
        "what the backup holds goes"
    );
    assert!(saves.join("Upper.ZIP").exists(), "an upper case archive stays");
    assert!(saves.join("Manual").join("old.zip").exists(), "a nested archive stays");
}

#[test]
fn a_folder_left_holding_only_archives_is_nothing_to_wipe() {
    let root = TestDir::new("hub-wipe-again");
    let server = Server {
        folder: root.to_string_lossy().into_owned(),
        ..Server::default()
    };
    let saves = server.saves_dir();
    fs::create_dir_all(saves.join("Manual")).unwrap();
    fs::write(saves.join("Manual").join("old.zip"), "b").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server],
            ..Config::default()
        },
        false,
    );
    // As after a wipe, before the server has written a new world.
    assert_eq!(engine.wipe_now(0), Ok(()));
    assert!(saves.join("Manual").join("old.zip").exists());
}

#[cfg(windows)]
#[test]
fn a_wipe_finishes_when_the_backup_already_removed_a_dated_copy() {
    let root = TestDir::new("hub-wipe-dated");
    let server = Server {
        folder: root.to_string_lossy().into_owned(),
        ..Server::default()
    };
    let saves = server.saves_dir();
    fs::create_dir_all(&saves).unwrap();
    let world = saves.join(format!("{}.ark", server.map));
    let copy = saves.join(format!("{}_01.11.2026_10.00.00.ark", server.map));
    fs::write(&world, "world").unwrap();
    fs::write(&copy, "older world").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server],
            ..Config::default()
        },
        false,
    );
    assert_eq!(engine.wipe_now(0), Ok(()));
    assert!(!world.exists() && !copy.exists());
}

#[cfg(windows)]
#[test]
fn wipe_keeps_unarchived() {
    let root = TestDir::new("hub-wipe-unarchived");
    let server = Server {
        folder: root.to_string_lossy().into_owned(),
        ..Server::default()
    };
    let saves = server.saves_dir();
    fs::create_dir_all(&saves).unwrap();
    fs::write(saves.join(format!("{}.ark", server.map)), "world").unwrap();
    let keeper = "keeper_04.11.2026_10.15.00.arkprofile";
    fs::write(saves.join(keeper), "keeper").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server],
            ..Config::default()
        },
        false,
    );
    assert_eq!(engine.wipe_now(0), Ok(()));
    let zips: Vec<PathBuf> = fs::read_dir(&saves)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| backup::is_archive(p))
        .collect();
    let archived = zips.iter().any(|zip| backup::entries(zip).unwrap().iter().any(|n| n == keeper));
    assert!(saves.join(keeper).exists() || archived, "the profile is on disk or in the backup");
    // Only what the backup holds goes; a file it doesn't is kept.
    let dir = root.join("manifest");
    fs::create_dir_all(dir.join("sub")).unwrap();
    fs::write(dir.join("sub").join("held.ark"), "x").unwrap();
    fs::write(dir.join("sub").join("left.arkprofile"), "y").unwrap();
    let held: HashMap<PathBuf, (u64, u32)> = [(dir.join("sub").join("held.ark"), (1, crc32fast::hash(b"x")))].into();
    assert_eq!(remove_archived(&dir.join("sub"), &held).unwrap(), 1);
    assert!(!dir.join("sub").join("held.ark").exists() && dir.join("sub").join("left.arkprofile").exists());
}

#[cfg(windows)]
#[test]
fn a_file_replaced_after_the_backup_is_kept() {
    use std::os::windows::fs::OpenOptionsExt;
    let root = TestDir::new("hub-wipe-replaced");
    fs::create_dir_all(&root).unwrap();
    let (same, swapped, locked, read_only) = (
        root.join("same.ark"),
        root.join("swapped.ark"),
        root.join("locked.ark"),
        root.join("ro.arkprofile"),
    );
    for path in [&same, &swapped, &locked, &read_only] {
        fs::write(path, "abc").unwrap();
    }
    let mut permissions = fs::metadata(&read_only).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&read_only, permissions).unwrap();
    let sums: HashMap<PathBuf, (u64, u32)> = [&same, &swapped, &locked, &read_only]
        .into_iter()
        .map(|p| (p.clone(), (3, crc32fast::hash(b"abc"))))
        .collect();
    // Rewritten at the same length after the backup was checked: not the file it holds.
    fs::write(&swapped, "xyz").unwrap();
    assert_eq!(remove_archived(&swapped, &sums).unwrap(), 1);
    // A virus scanner reads what was just written, and is done a moment later.
    let scanned = root.join("scanned.ark");
    fs::write(&scanned, "abc").unwrap();
    let sums_of_it = HashMap::from([(scanned.clone(), sums[&same])]);
    let scanner = fs::OpenOptions::new().read(true).share_mode(1).open(&scanned).unwrap();
    let scan = thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        drop(scanner);
    });
    assert_eq!(remove_archived(&scanned, &sums_of_it).unwrap(), 0, "waited for");
    assert!(!scanned.exists());
    scan.join().unwrap();
    assert!(swapped.exists(), "the replaced file stays");
    // Held open for writing, it can't be checked on a handle nobody writes through, so it stays.
    let writer = fs::OpenOptions::new().write(true).open(&locked).unwrap();
    assert_eq!(remove_archived(&locked, &sums).unwrap(), 1, "kept, without stopping the wipe");
    drop(writer);
    assert!(locked.exists());
    assert_eq!(remove_archived(&same, &sums).unwrap(), 0);
    assert_eq!(remove_archived(&read_only, &sums).unwrap(), 0);
    assert!(!same.exists() && !read_only.exists(), "unchanged files go, read-only ones too");
}

#[cfg(windows)]
#[test]
fn one_file_that_wont_go_doesnt_stop_the_wipe() {
    let root = TestDir::new("hub-wipe-continues");
    let dir = root.join("saves");
    fs::create_dir_all(&dir).unwrap();
    let (a, held, z) = (dir.join("a.ark"), dir.join("m.arkprofile"), dir.join("z.arktribe"));
    for path in [&a, &held, &z] {
        fs::write(path, "abc").unwrap();
    }
    let sums: HashMap<PathBuf, (u64, u32)> = [&a, &held, &z]
        .into_iter()
        .map(|p| (p.clone(), (3, crc32fast::hash(b"abc"))))
        .collect();
    let writer = fs::OpenOptions::new().write(true).open(&held).unwrap();
    assert_eq!(remove_archived(&dir, &sums).unwrap(), 1, "the held file is counted as kept");
    drop(writer);
    assert!(held.exists() && !a.exists() && !z.exists(), "the files around it still go");
}

#[cfg(windows)]
#[test]
fn a_world_that_couldnt_be_deleted_is_no_wipe() {
    use std::os::windows::fs::OpenOptionsExt;
    let root = TestDir::new("hub-wipe-world-held");
    let server = Server {
        folder: root.to_string_lossy().into_owned(),
        ..Server::default()
    };
    let saves = server.saves_dir();
    fs::create_dir_all(&saves).unwrap();
    let world = saves.join(format!("{}.ark", server.map));
    fs::write(&world, "world").unwrap();
    fs::write(saves.join("123.arkprofile"), "player").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    // A reader denies delete sharing without preventing the stable-world backup probe.
    let reader = fs::OpenOptions::new().read(true).share_mode(1 | 2).open(&world).unwrap();
    let result = engine.wipe_now(0);
    drop(reader);
    assert!(result.as_ref().is_err_and(|e| e.contains("world wasn't wiped")), "{result:?}");
    assert!(world.exists(), "the world is still there, so the wipe isn't reported done");
}

#[test]
fn a_rollback_stops_when_its_backup_fails() {
    let root = TestDir::new("hub-rollback-backup");
    // A file where the backup folder should be, as an unwritable backup drive.
    let blocked = root.join("blocked");
    let server = Server {
        folder: root.join("server").to_string_lossy().into_owned(),
        backup_dir: blocked.to_string_lossy().into_owned(),
        ..Server::default()
    };
    fs::create_dir_all(server.win64()).unwrap();
    fs::write(server.server_exe(), "exe").unwrap();
    fs::create_dir_all(server.saves_dir()).unwrap();
    fs::write(server.saves_dir().join(format!("{}.ark", server.map)), "world").unwrap();
    fs::write(&blocked, "not a folder").unwrap();
    let steamcmd = root.join("steamcmd.exe");
    fs::write(&steamcmd, "x").unwrap();
    let config = Config {
        servers: vec![server],
        steamcmd_path: steamcmd.to_string_lossy().into_owned(),
        ..Config::default()
    };
    let engine = Engine::new(config, false);
    engine.rollback(0, "not-a-manifest".into(), false);
    // Generous: the loop ends as soon as the job does, and a busy machine slows the backup.
    let deadline = Instant::now() + Duration::from_secs(60);
    while engine.live()[0].job.is_some() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let log = engine.live()[0].log.clone();
    assert!(log.iter().any(|l| l.contains("was not rolled back")), "{log:?}");
    assert!(
        !log.iter().any(|l| l.contains("Rollback failed")),
        "the download never began: {log:?}"
    );
    assert_eq!(engine.state_of(0), Some(State::Stopped));
}

#[test]
fn a_rollback_needs_a_backup_of_saves_without_the_world_too() {
    let root = TestDir::new("hub-rollback-profiles");
    let server = Server {
        folder: root.join("server").to_string_lossy().into_owned(),
        ..Server::default()
    };
    fs::create_dir_all(server.win64()).unwrap();
    fs::write(server.server_exe(), "exe").unwrap();
    fs::create_dir_all(server.saves_dir()).unwrap();
    // Player files and a world under another name, but no <map>.ark.
    fs::write(server.saves_dir().join("123.arkprofile"), "player").unwrap();
    fs::write(server.saves_dir().join("Renamed.ark"), "world").unwrap();
    let steamcmd = root.join("steamcmd.exe");
    fs::write(&steamcmd, "x").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server],
            steamcmd_path: steamcmd.to_string_lossy().into_owned(),
            ..Config::default()
        },
        false,
    );
    engine.rollback(0, "not-a-manifest".into(), false);
    // Generous: the loop ends as soon as the job does, and a busy machine slows the backup.
    let deadline = Instant::now() + Duration::from_secs(60);
    while engine.live()[0].job.is_some() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let log = engine.live()[0].log.clone();
    // Another map's world isn't this server's, so no backup holds it whole and nothing changes.
    assert!(!log.iter().any(|l| l.contains("Backup saved")), "{log:?}");
    assert!(log.iter().any(|l| l.contains("was not rolled back")), "{log:?}");
    assert_eq!(
        fs::read_to_string(engine.server(0).unwrap().server_exe()).unwrap(),
        "exe",
        "the server program wasn't touched"
    );
}

#[test]
fn a_copy_backs_up_every_save_it_replaces_or_copies_nothing() {
    let root = TestDir::new("hub-import-backup");
    let blocked = root.join("blocked");
    fs::create_dir_all(&root).unwrap();
    fs::write(&blocked, "not a folder").unwrap();
    // Profiles are left out of this server's own backups, and the second map is never in them.
    let server = Server {
        folder: root.join("server").to_string_lossy().into_owned(),
        backup_dir: blocked.to_string_lossy().into_owned(),
        include_profiles: false,
        ..Server::default()
    };
    let source = root.join("source");
    let saved = Path::new("ShooterGame").join("Saved").join("SavedArks");
    let files = [
        saved.join("Other").join("Other.ark"),
        saved.join(&server.map).join("123.arkprofile"),
    ];
    for (top, text) in [(Path::new(&server.folder), "mine"), (source.as_path(), "theirs")] {
        for file in &files {
            fs::create_dir_all(top.join(file).parent().unwrap()).unwrap();
            fs::write(top.join(file), text).unwrap();
        }
    }
    fs::create_dir_all(server.win64()).unwrap();
    fs::write(server.server_exe(), "exe").unwrap();
    let other = Path::new(&server.folder).join(&files[0]);
    let engine = Engine::new(
        Config {
            servers: vec![server],
            ..Config::default()
        },
        false,
    );
    let finish = |engine: &Arc<Engine>| {
        // Generous: the loop ends as soon as the work does, and a busy machine slows the backup.
        let deadline = Instant::now() + Duration::from_secs(60);
        while engine.state_of(0) != Some(State::Stopped) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
    };
    engine
        .import_files(&engine.server(0).unwrap().endpoint, source.clone(), false)
        .unwrap();
    finish(&engine);
    assert_eq!(fs::read_to_string(&other).unwrap(), "mine", "no backup, no copy");
    let backups = root.join("backups");
    engine.config().servers[0].backup_dir = backups.to_string_lossy().into_owned();
    engine.import_files(&engine.server(0).unwrap().endpoint, source, false).unwrap();
    finish(&engine);
    assert_eq!(fs::read_to_string(&other).unwrap(), "theirs");
    let folder = engine.server(0).unwrap().backups_dir().join(backup::IMPORT_FOLDER);
    let zip = fs::read_dir(&folder).unwrap().next().unwrap().unwrap().path();
    assert!(
        engine.live()[0].log.iter().any(|l| l.contains(&zip.display().to_string())),
        "the log names the backup"
    );
    let mut archive = zip::ZipArchive::new(fs::File::open(&zip).unwrap()).unwrap();
    for file in &files {
        let name = Path::new(&file).to_string_lossy().replace('\\', "/");
        let mut text = String::new();
        io::Read::read_to_string(&mut archive.by_name(&name).unwrap(), &mut text).unwrap();
        assert_eq!(text, "mine", "{name}");
    }
}

fn backup_cluster((run, running): (Option<launch::Effective>, bool), server: &Server) -> (String, PathBuf) {
    match run.filter(|_| running) {
        Some(run) => launch::cluster_place_of(run, server),
        None => launch::cluster_place(server),
    }
}

#[test]
fn a_running_servers_backup_takes_the_cluster_it_was_started_in() {
    let s = Server {
        folder: r"C:\S\A".into(),
        cluster_id: "new".into(),
        cluster_dir: r"D:\New".into(),
        ..Server::default()
    };
    let run = launch::effective(&Server {
        cluster_id: "old".into(),
        cluster_dir: r"D:\Old".into(),
        ..s.clone()
    });
    assert_eq!(
        backup_cluster((Some(run.clone()), true), &s),
        ("old".to_string(), PathBuf::from(r"D:\Old"))
    );
    assert_eq!(
        backup_cluster((Some(run), false), &s),
        ("new".to_string(), PathBuf::from(r"D:\New")),
        "stopped: the next start's"
    );
}

#[test]
fn a_missing_cluster_folder_makes_the_backup_incomplete() {
    let root = TestDir::new("hub-missing-cluster");
    let server = Server {
        endpoint: "a".into(),
        folder: root.join("a").to_string_lossy().into_owned(),
        include_cluster: true,
        cluster_id: "c".into(),
        cluster_dir: root.join("unplugged").to_string_lossy().into_owned(),
        ..Server::default()
    };
    fs::create_dir_all(server.saves_dir()).unwrap();
    fs::write(server.saves_dir().join(format!("{}.ark", server.map)), "world").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            ..Config::default()
        },
        false,
    );
    assert!(!engine.backup_blocking(0, &server, true, false));
    assert!(
        engine.live()[0].log.iter().any(|l| l.contains("isn't there")),
        "{:?}",
        engine.live()[0].log
    );
    // Named incomplete from the start, so no retention can take it for a whole backup.
    let names = || {
        fs::read_dir(server.backups_dir())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".zip"))
            .collect::<Vec<_>>()
    };
    assert!(
        !names().is_empty() && names().iter().all(|name| name.contains("_Incomplete_")),
        "{:?}",
        names()
    );
    // A cluster folder that's there but whose cluster no one has used yet is fine, with a line saying so.
    fs::create_dir_all(root.join("unplugged")).unwrap();
    assert!(engine.backup_blocking(0, &server, true, false));
    assert!(
        engine.live()[0].log.iter().any(|l| l.contains("has no data")),
        "{:?}",
        engine.live()[0].log
    );
}

#[test]
fn an_offline_cluster_folder_costs_no_backup_history() {
    let root = TestDir::new("hub-fr1");
    let server = Server {
        endpoint: "a".into(),
        folder: root.join("a").to_string_lossy().into_owned(),
        include_cluster: true,
        cluster_id: "c".into(),
        cluster_dir: root.join("unplugged").to_string_lossy().into_owned(),
        max_backups: 2,
        tiered_backups: false,
        ..Server::default()
    };
    fs::create_dir_all(server.saves_dir()).unwrap();
    fs::write(server.saves_dir().join(format!("{}.ark", server.map)), "world").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            ..Config::default()
        },
        false,
    );
    let zips = || {
        fs::read_dir(server.backups_dir())
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "zip"))
            .collect::<Vec<_>>()
    };
    for day in 1..=4 {
        assert!(!engine.backup_blocking(0, &server, false, false));
        // As if each was made on a day of its own.
        let fresh = zips().into_iter().find(|p| !p.to_string_lossy().contains(".01.2026_")).unwrap();
        fs::rename(
            fresh,
            server
                .backups_dir()
                .join(format!("{}_Incomplete_{day:02}.01.2026_00.00.00.zip", server.map)),
        )
        .unwrap();
        assert_eq!(zips().len(), day, "each holds a whole world, and nothing whole is newer");
    }
    // Whole again: the server's own limit of two takes the older ones, and the console says so.
    fs::create_dir_all(root.join("unplugged")).unwrap();
    assert!(engine.backup_blocking(0, &server, false, false));
    assert_eq!(zips().len(), 2, "the newest incomplete one and the whole one");
    assert!(
        engine.live()[0]
            .log
            .iter()
            .any(|l| l.contains("Deleted 3 older incomplete backups")),
        "{:?}",
        engine.live()[0].log
    );
}

/// A server whose cluster folder is gone, so every backup of it is incomplete, and the incomplete ones it already has:
/// one a day, made by this app.
fn incomplete_for_days(name: &str, days: usize, set: impl FnOnce(&mut Server)) -> (PathBuf, Arc<Engine>, Server) {
    let root = std::env::temp_dir().join(format!("hub-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let mut server = Server {
        endpoint: "a".into(),
        folder: root.join("a").to_string_lossy().into_owned(),
        include_cluster: true,
        cluster_id: "c".into(),
        cluster_dir: root.join("unplugged").to_string_lossy().into_owned(),
        tiered_backups: false,
        ..Server::default()
    };
    set(&mut server);
    fs::create_dir_all(server.saves_dir()).unwrap();
    fs::write(server.saves_dir().join(format!("{}.ark", server.map)), "world").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    assert!(!engine.backup_blocking(0, &server, false, false));
    let first = zips_in(&server).pop().unwrap();
    for day in 0..days {
        fs::copy(
            &first,
            server.backups_dir().join(format!(
                "{}_Incomplete_{:02}.{:02}.2026_00.00.00.zip",
                server.map,
                day % 28 + 1,
                day / 28 + 1
            )),
        )
        .unwrap();
    }
    fs::remove_file(first).unwrap();
    (root, engine, server)
}

fn zips_in(server: &Server) -> Vec<PathBuf> {
    fs::read_dir(server.backups_dir())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "zip"))
        .collect()
}

#[test]
fn incomplete_backups_with_no_whole_one_are_held_to_the_servers_number() {
    for (max, kept) in [(2, 10), (12, 12), (30, 16)] {
        let (root, engine, server) = incomplete_for_days(&format!("fr1-max{max}"), 15, |s| s.max_backups = max);
        let name = |mark: &str| server.backups_dir().join(format!("{}_{mark}.zip", server.map));
        let day = |day: u32| name(&format!("Incomplete_{day:02}.01.2026_00.00.00"));
        // Never one the person made, of another server, or of a map that isn't this one.
        let others = [
            name("Incomplete_01.01.2025_00.00.00_Manual"),
            name("Incomplete_01.01.2025_00.00.00"),
            server.backups_dir().join("Other_Incomplete_01.01.2025_00.00.00.zip"),
        ];
        fs::copy(day(1), &others[0]).unwrap();
        fs::copy(day(1), &others[2]).unwrap();
        let mut foreign = zip::ZipWriter::new(fs::File::create(&others[1]).unwrap());
        foreign.start_file("x", zip::write::SimpleFileOptions::default()).unwrap();
        foreign.finish().unwrap();
        assert!(!engine.backup_blocking(0, &server, false, false));
        assert_eq!(zips_in(&server).len() - others.len(), kept, "of 16, with at most {max}");
        assert_eq!(
            (1..=15).filter(|d| !day(*d).exists()).collect::<Vec<_>>(),
            (1..=16 - kept as u32).collect::<Vec<_>>(),
            "the oldest go"
        );
        assert!(others.iter().all(|path| path.exists()), "{others:?}");
        let said = engine.live()[0]
            .log
            .iter()
            .any(|l| l.contains("older incomplete backup") && l.contains(&format!("Deleted {} ", 16 - kept)));
        assert_eq!(said, kept < 16, "{:?}", engine.live()[0].log);
        // Whole again: its own number counts then, whatever the fewest was.
        fs::create_dir_all(root.join("unplugged")).unwrap();
        assert!(engine.backup_blocking(0, &server, false, false));
        let left = zips_in(&server);
        assert_eq!(left.len() - others.len(), kept.saturating_add(1).min(max as usize), "{left:?}");
        assert!(others.iter().all(|path| path.exists()));
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn incomplete_backups_with_no_number_set_all_stay_and_are_told_of_daily() {
    // Tiers that keep nothing for long: they alone never take the only copies.
    let (root, engine, server) = incomplete_for_days("fr1-tiers", 19, |s| {
        (s.tiered_backups, s.keep_all_hours, s.per_day_days, s.per_day, s.daily_days) = (true, 1, 0, 0, 0)
    });
    let told = || {
        lock(&engine.notices)
            .list()
            .iter()
            .filter(|n| n.tone == crate::notices::Tone::Bad && n.text.contains("incomplete backups ("))
            .map(|n| n.text.clone())
            .collect::<Vec<_>>()
    };
    let timed = || {
        engine.backup_as(0, None, BackupKind::Timed).unwrap();
        assert!(within(Duration::from_secs(30), || !engine.live()[0].backing_up));
        thread::sleep(Duration::from_millis(200));
    };
    timed();
    assert_eq!((zips_in(&server).len(), told().len()), (20, 0));
    for _ in 0..3 {
        timed();
    }
    assert_eq!(zips_in(&server).len(), 23, "none is deleted");
    assert_eq!(told().len(), 1, "once a day: {:?}", told());
    assert!(
        told()[0].starts_with("The timed backup failed") && told()[0].contains("21 incomplete backups (") && told()[0].contains("B)"),
        "{:?}",
        told()
    );
    assert_eq!(
        engine.live()[0]
            .log
            .iter()
            .filter(|l| l.contains("incomplete backups (") && !l.contains("timed backup"))
            .count(),
        3,
        "the console has each"
    );
    a_day_passes(&mut engine.live()[0]);
    timed();
    assert_eq!(told().len(), 2, "and again the next day");
    fs::create_dir_all(root.join("unplugged")).unwrap();
    assert!(engine.backup_blocking(0, &server, false, false));
    assert!(zips_in(&server).len() < 24, "a whole one lets the tiers have them");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_daily_alert_says_when_older_incomplete_backups_are_deleted() {
    let (root, engine, server) = incomplete_for_days("fr1-alert", 12, |s| s.max_backups = 10);
    engine.backup_as(0, None, BackupKind::Timed).unwrap();
    let told = |text: &str| {
        lock(&engine.notices)
            .list()
            .iter()
            .any(|n| n.text.starts_with("The timed backup failed") && n.text.contains(text))
    };
    assert!(
        within(Duration::from_secs(30), || told("Deleted 3 older incomplete")),
        "{:?}",
        engine.live()[0].log
    );
    assert_eq!(zips_in(&server).len(), 10);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn no_incomplete_backup_is_deleted_in_a_shared_folder() {
    let (root, engine, server) = incomplete_for_days("fr1-shared", 15, |s| {
        (s.max_backups, s.backup_dir) = (2, Path::new(&s.folder).with_file_name("backups").to_string_lossy().into_owned())
    });
    engine.config().servers.push(Server {
        name: "b".into(),
        endpoint: "b".into(),
        folder: root.join("b").to_string_lossy().into_owned(),
        backup_dir: server.backup_dir.clone(),
        ..Server::default()
    });
    engine.live().push(Live::default());
    assert!(!engine.backup_blocking(0, &server, false, false));
    assert_eq!(zips_in(&server).len(), 16);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_console_error_says_when_its_address_was_guessed() {
    let binds = launch::Effective {
        rcon_port: 27030,
        guessed: true,
        ..launch::Effective::default()
    };
    assert!(guessed_note(&binds, "refused".into()).contains("127.0.0.1:27030, guessed from the settings"));
    assert_eq!(guessed_note(&launch::Effective::default(), "refused".into()), "refused");
}

#[test]
fn a_backup_never_prunes_another_servers_backups_in_a_shared_folder() {
    let root = TestDir::new("hub-shared-backups");
    let backups = root.join("backups").to_string_lossy().into_owned();
    let server = |name: &str| Server {
        name: name.into(),
        endpoint: name.into(),
        folder: root.join(name).to_string_lossy().into_owned(),
        backup_dir: backups.clone(),
        max_backups: 1,
        ..Server::default()
    };
    let (a, b) = (server("a"), server("b"));
    fs::create_dir_all(b.saves_dir()).unwrap();
    fs::write(b.saves_dir().join(format!("{}.ark", b.map)), "world").unwrap();
    fs::create_dir_all(a.backups_dir()).unwrap();
    let theirs = a.backups_dir().join(format!("{}_01.11.2026_10.00.00.zip", a.map));
    fs::write(&theirs, "a's backup").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![a, b.clone()],
            ..Config::default()
        },
        false,
    );
    assert!(engine.backup_blocking(1, &b, false, false));
    assert!(theirs.exists(), "the other server's last backup stays");
    assert!(engine.live()[1].log.iter().any(|l| l.contains("were not pruned")));
}

#[cfg(windows)]
#[test]
fn backups_reached_through_a_junction_into_the_cache_are_never_deleted_with_it() {
    let root = TestDir::new("hub-cache-alias");
    let servers = root.join("Servers");
    let config = Config {
        servers_folder: servers.to_string_lossy().into_owned(),
        ..Config::default()
    };
    let inside = config.update_cache().join("kept");
    fs::create_dir_all(&inside).unwrap();
    fs::write(inside.join("backup.zip"), "backup").unwrap();
    let alias = root.join("alias");
    assert!(crate::paths::junction(&alias, &inside), "create a junction to the backup folder");
    let server = Server {
        folder: root.join("server").to_string_lossy().into_owned(),
        backup_dir: alias.to_string_lossy().into_owned(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![server],
            ..config
        },
        false,
    );
    assert!(!engine.config().server_in_update_cache(), "the alias doesn't look like the cache");
    engine.delete_cache();
    let deadline = Instant::now() + Duration::from_secs(60);
    while engine.cache_busy.load(Ordering::Acquire) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(inside.join("backup.zip").exists(), "the backups stay");
}

#[test]
fn a_copy_never_replaces_a_save_that_turned_up_after_its_backup() {
    let root = TestDir::new("hub-import-late");
    let (source, folder) = (root.join("source"), root.join("server"));
    let late = Path::new("ShooterGame")
        .join("Saved")
        .join("SavedArks")
        .join("TheIsland_WP")
        .join("123.arkprofile");
    let backed = Path::new("ShooterGame")
        .join("Saved")
        .join("Config")
        .join("WindowsServer")
        .join("Game.ini");
    let game = Path::new("ShooterGame").join("Binaries").join("Win64").join("game.dll");
    for (top, text) in [(&source, "theirs"), (&folder, "mine")] {
        for file in [&late, &backed, &game] {
            fs::create_dir_all(top.join(file).parent().unwrap()).unwrap();
            fs::write(top.join(file), text).unwrap();
        }
    }
    // The backup held Game.ini; the profile appeared in the source only after it was made.
    let backed_up: HashSet<PathKey> = [path_key(&folder.join(&backed))].into();
    let cancel = AtomicBool::new(false);
    let copied = steam::copy_folder_replacing(
        &source,
        &folder,
        &[],
        |target| import_may_replace(&folder, &backed_up, target),
        &cancel,
        |_| {},
    );
    assert!(copied.is_err());
    for file in [&late, &backed, &game] {
        assert_eq!(fs::read_to_string(folder.join(file)).unwrap(), "mine", "nothing was copied");
    }
}
#[test]
fn a_copy_backs_up_plugin_settings_and_databases_it_replaces() {
    let root = TestDir::new("hub-import-plugins");
    let (source, folder) = (root.join("source"), root.join("server"));
    let win64 = Path::new("ShooterGame").join("Binaries").join("Win64");
    let plugin = win64.join("ArkApi").join("Plugins").join("Shop");
    let engine_plugin = Path::new("ShooterGame").join("Plugins").join("Tool");
    let own = [
        plugin.join("config.json"),
        plugin.join("shop.db"),
        win64.join("banlist.txt"),
        Path::new("ShooterGame").join("Saved").join("Config").join("Game.ini"),
        engine_plugin.join("settings.json"),
        engine_plugin.join("data.db"),
    ];
    let game = [
        engine_plugin.join("Tool.dll"),
        engine_plugin.join("Tool.pak"),
        win64.join("ArkAscendedServer.exe"),
        Path::new("ShooterGame").join("Content").join("big.pak"),
        win64.join("ShooterGame").join("Mods").join("83374").join("1_mod").join("m.pak"),
        Path::new("ShooterGame").join("Saved").join("Logs").join("old.log"),
    ];
    for (top, text) in [(&source, "theirs"), (&folder, "mine")] {
        for file in own.iter().chain(&game) {
            fs::create_dir_all(top.join(file).parent().unwrap()).unwrap();
            fs::write(top.join(file), text).unwrap();
        }
    }
    let keys = |files: &[PathBuf]| files.iter().map(|f| path_key(f)).collect::<HashSet<PathKey>>();
    let found = files_a_copy_replaces(&source, &folder, &[]).unwrap();
    assert_eq!(
        keys(&found),
        keys(&own.iter().map(|f| folder.join(f)).collect::<Vec<_>>()),
        "every file of the operator's it replaces, and no game file"
    );
    let cancel = AtomicBool::new(false);
    let unbacked = HashSet::new();
    assert!(
        steam::copy_folder_replacing(
            &source,
            &folder,
            &[],
            |target| import_may_replace(&folder, &unbacked, target),
            &cancel,
            |_| {}
        )
        .is_err(),
        "a plugin's settings are never replaced unbacked"
    );
    assert_eq!(fs::read_to_string(folder.join(&own[0])).unwrap(), "mine");
}

#[test]
fn a_copy_into_an_install_holds_every_server_that_runs_from_it() {
    let root = TestDir::new("hub-import-sharing");
    let (source, install) = (root.join("source"), root.join("install"));
    fs::create_dir_all(source.join("Engine")).unwrap();
    fs::write(source.join("Engine").join("game.dll"), "theirs").unwrap();
    fs::create_dir_all(&install).unwrap();
    let profile = |name: &str| Server {
        name: name.into(),
        endpoint: name.into(),
        folder: install.to_string_lossy().into_owned(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![profile("a"), profile("b")],
            ..Config::default()
        },
        false,
    );
    // The other profile is busy with its own work in the same install.
    engine.live()[1].state = State::Updating;
    engine
        .import_files(&engine.server(0).unwrap().endpoint, source.clone(), false)
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while engine.state_of(0) != Some(State::Stopped) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(!install.join("Engine").join("game.dll").exists(), "nothing was copied");
    engine.live()[1].state = State::Stopped;
    engine.import_files(&engine.server(0).unwrap().endpoint, source, false).unwrap();
    thread::sleep(Duration::from_millis(50));
    let deadline = Instant::now() + Duration::from_secs(60);
    while engine.state_of(0) != Some(State::Stopped) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(install.join("Engine").join("game.dll").exists());
    assert_eq!(engine.state_of(1), Some(State::Stopped), "given back afterwards");
}
#[cfg(windows)]
#[test]
fn a_saves_folder_that_cant_be_looked_at_still_needs_the_backup_before_a_rollback() {
    let root = TestDir::new("hub-rollback-unreadable");
    // A name Windows refuses to look up, standing in for a folder whose details are denied.
    let server = Server {
        folder: root.join("server").to_string_lossy().into_owned(),
        map: "Bad?Map".into(),
        ..Server::default()
    };
    fs::create_dir_all(server.saves_dir().parent().unwrap()).unwrap();
    let looked = fs::metadata(server.saves_dir());
    assert!(looked.as_ref().is_err_and(|e| e.kind() != io::ErrorKind::NotFound), "{looked:?}");
    fs::create_dir_all(server.win64()).unwrap();
    fs::write(server.server_exe(), "exe").unwrap();
    let steamcmd = root.join("steamcmd.exe");
    fs::write(&steamcmd, "x").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server],
            steamcmd_path: steamcmd.to_string_lossy().into_owned(),
            ..Config::default()
        },
        false,
    );
    engine.rollback(0, "not-a-manifest".into(), false);
    // Generous: the loop ends as soon as the job does, and a busy machine slows the backup.
    let deadline = Instant::now() + Duration::from_secs(60);
    while engine.live()[0].job.is_some() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let log = engine.live()[0].log.clone();
    assert!(log.iter().any(|l| l.contains("was not rolled back")), "{log:?}");
    assert!(
        !log.iter().any(|l| l.contains("Rollback failed")),
        "the download never began: {log:?}"
    );
}

fn wait_stopped(engine: &Engine, index: usize) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while engine.state_of(index) != Some(State::Stopped) {
        assert!(Instant::now() < deadline, "the work never finished");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn mod_cleanup_keeps_what_other_profiles_on_the_install_need() {
    let root = TestDir::new("hub-mods-shared");
    let folder = root.join("install").to_string_lossy().into_owned();
    let a = Server {
        name: "a".into(),
        endpoint: "a".into(),
        folder: folder.clone(),
        mods: vec![1],
        ..Server::default()
    };
    let b = Server {
        name: "b".into(),
        endpoint: "b".into(),
        folder,
        mods: vec![2],
        ..Server::default()
    };
    let dir = a.mods_dir();
    for name in ["1_mine", "2_twins", "3_nobodys"] {
        fs::create_dir_all(dir.join(name)).unwrap();
    }
    let engine = Engine::new(
        Config {
            servers: vec![a, b],
            ..Config::default()
        },
        false,
    );
    engine.fail_saves.store(true, Ordering::SeqCst);
    // Not while the twin is busy: its files could change under it.
    engine.live()[1].state = State::Running;
    engine.clean_mods(0);
    wait_stopped(&engine, 0);
    assert!(dir.join("3_nobodys").is_dir(), "nothing is touched while the twin runs");
    engine.live()[1].state = State::Stopped;
    engine.clean_mods(0);
    wait_stopped(&engine, 0);
    assert!(dir.join("1_mine").is_dir() && dir.join("2_twins").is_dir(), "the twin's mods stay");
    assert!(!dir.join("3_nobodys").exists());
    engine.reset_mods(0, "a");
    wait_stopped(&engine, 0);
    assert!(!dir.join("1_mine").exists(), "a reset takes this server's mods");
    assert!(dir.join("2_twins").is_dir(), "but never the twin's");
    assert_eq!(engine.state_of(1), Some(State::Stopped), "the twin is given back");
}

fn desktop_mod_import_host(root: &Path) -> (Arc<Engine>, String) {
    let mut config: Config = serde_json::from_str(include_str!("../golden/config_legacy.json")).unwrap();
    for server in &mut config.servers {
        server.folder = root.join(&server.name).to_string_lossy().into_owned();
        fs::create_dir_all(&server.folder).unwrap();
    }
    let endpoint = config.servers[0].endpoint.clone();
    let host = Engine::new(config, false);
    host.use_test_settings_target(&root.join("config.json"));
    host.keep_notices(root.join("notices.json"))
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    (host, endpoint)
}

fn assert_mod_import_notice(host: &Engine, root: &Path, endpoint: &str, message: &str) {
    host.save_notices().unwrap();
    let mut reloaded = crate::notices::Notices::default();
    reloaded.bring_back(&fs::read(root.join("notices.json")).unwrap()).unwrap();
    assert!(
        reloaded
            .list()
            .iter()
            .any(|notice| { notice.endpoint == endpoint && notice.text == message && notice.tone == crate::notices::Tone::Good }),
        "{:?}",
        reloaded.list()
    );
}

#[test]
fn mod_import_list_outlives_the_caller_and_follows_the_endpoint() {
    let root = TestDir::new("hub-mod-import-list-host");
    let (host, endpoint) = desktop_mod_import_host(&root);
    let other = host.server(1).unwrap();
    let path = root.join("mods.json");
    fs::write(
        &path,
        r#"[{"Id":"928708","Name":"Already on the list"},{"Id":"42","Name":"Forty Two","DevMode":true}]"#,
    )
    .unwrap();
    let caller = Arc::clone(&host);
    let preview = caller
        .preview_mod_import(&endpoint, mods::ModImportSource::ListFile(path))
        .unwrap()
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    assert!(preview.source.is_none());

    // Keep the import in flight while the client leaves and profiles move.
    let save = lock(&host.save_lock);
    let import = caller
        .import_mod_list(&endpoint, None, preview.list, preview.marks, false, None)
        .unwrap();
    assert_eq!(host.mod_import_progress(&endpoint), Some("Importing the mod list"));
    let error = caller.import_mod_files(&endpoint, PathBuf::new(), vec![], false).unwrap_err();
    assert!(error.contains("already in progress"), "{error}");
    {
        let mut config = host.config();
        let mut live = host.live();
        config.servers.swap(0, 1);
        live.swap(0, 1);
    }
    drop(caller);
    drop(save);
    import.join().unwrap().unwrap();

    assert_eq!(host.mod_import_progress(&endpoint), None);
    let saved: Config = serde_json::from_slice(&fs::read(root.join("config.json")).unwrap()).unwrap();
    assert_eq!(saved.servers[0].endpoint, other.endpoint);
    assert_eq!(saved.servers[0].mods, other.mods);
    let alpha = &saved.servers[1];
    assert_eq!(alpha.endpoint, endpoint);
    assert_eq!(alpha.mods, [731604991, 928708, 42]);
    assert_eq!(alpha.disabled_mods, [928708]);
    assert_eq!(alpha.passive_mods, [731604991]);
    assert_eq!(alpha.dev_mods, [42]);
    assert_eq!(alpha.mod_names[&42], "Forty Two");
    assert_mod_import_notice(&host, &root, &endpoint, "Imported 2 mods");
}

#[test]
fn disk_scan_cannot_add_mods_if_the_install_changes_before_the_save() {
    let root = TestDir::new("hub-mod-disk-scan-moved");
    let (host, endpoint) = desktop_mod_import_host(&root);
    let scanned = host.server(0).unwrap();
    let save = lock(&host.save_lock);
    let import = host
        .import_mod_list(
            &endpoint,
            None,
            vec![(42, String::new())],
            Default::default(),
            false,
            Some(scanned.folder),
        )
        .unwrap();
    host.config().servers[0].folder = root.join("different-install").to_string_lossy().into_owned();
    drop(save);
    assert!(import.join().unwrap().unwrap_err().contains("install folder changed"));
    assert_eq!(host.server(0).unwrap().mods, scanned.mods);
}

#[test]
fn mod_import_list_holds_closing_until_it_is_saved() {
    let root = TestDir::new("hub-mod-import-list-close");
    let (host, endpoint) = desktop_mod_import_host(&root);
    let save = lock(&host.save_lock);
    let import = host
        .import_mod_list(&endpoint, None, vec![(42, "Forty Two".into())], Default::default(), false, None)
        .unwrap();
    assert!(host.file_work_running(), "closing must wait for the list import");
    drop(save);
    import.join().unwrap().unwrap();
    assert!(!host.file_work_running());
}

#[test]
fn mod_import_folder_outlives_the_caller_and_keeps_the_desktop_result() {
    let root = TestDir::new("hub-mod-import-folder-host");
    let (host, endpoint) = desktop_mod_import_host(&root);
    let alpha = host.server(0).unwrap();
    let source = Server {
        folder: root.join("source").to_string_lossy().into_owned(),
        ..Server::default()
    };
    fs::create_dir_all(source.win64()).unwrap();
    fs::write(source.server_exe(), "").unwrap();
    let payload = source.mods_dir().join("42_payload");
    fs::create_dir_all(&payload).unwrap();
    fs::write(payload.join("mod.pak"), b"mod payload").unwrap();
    let record = serde_json::json!({
        "details":{"iD":42, "name":"Forty Two"},
        "installedFile":{"iD":142},
        "pathOnDisk":"83374/42_payload"
    });
    let library = mods::library_path(&source);
    fs::create_dir_all(library.parent().unwrap()).unwrap();
    let contents = serde_json::json!({"installedMods":[record]});
    fs::write(library, contents.to_string()).unwrap();

    let caller = Arc::clone(&host);
    let preview = caller
        .preview_mod_import(&endpoint, mods::ModImportSource::Folder(payload))
        .unwrap()
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    assert_eq!(preview.list, [(42, "Forty Two".into())]);
    // The list can move while the client is asking for confirmation.
    {
        let mut config = host.config();
        let mut live = host.live();
        config.servers.swap(0, 1);
        live.swap(0, 1);
    }
    let save = lock(&host.save_lock);
    let import = caller
        .import_mod_files(&endpoint, preview.source.unwrap(), preview.list, true)
        .unwrap();
    assert_eq!(host.mod_import_progress(&endpoint), Some("Importing mod files"));
    drop(caller);
    drop(save);
    import.join().unwrap().unwrap();

    assert_eq!(host.mod_import_progress(&endpoint), None);
    assert_eq!(host.state_of(1), Some(State::Stopped));
    let saved: Config = serde_json::from_slice(&fs::read(root.join("config.json")).unwrap()).unwrap();
    let imported = &saved.servers[1];
    assert_eq!(imported.endpoint, endpoint);
    assert_eq!(imported.mods, [42]);
    assert!(imported.disabled_mods.is_empty() && imported.passive_mods.is_empty() && imported.dev_mods.is_empty());
    assert_eq!(fs::read(alpha.mods_dir().join("42_payload/mod.pak")).unwrap(), b"mod payload");
    let copied: serde_json::Value = serde_json::from_slice(&fs::read(mods::library_path(&alpha)).unwrap()).unwrap();
    assert_eq!(copied["installedMods"], contents["installedMods"]);
    assert_mod_import_notice(&host, &root, &endpoint, "Imported 1 mods and verified the files of 1");
}

#[test]
fn mod_file_import_refuses_a_running_physical_sibling_and_non_absolute_roots() {
    let root = TestDir::new("hub-mod-import-hold");
    let source = root.join("source");
    let dest = root.join("dest");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&dest).unwrap();
    let main = Server {
        name: "Main".into(),
        endpoint: "main".into(),
        folder: dest.to_string_lossy().into_owned(),
        mods: vec![1],
        ..Server::default()
    };
    let twin = Server {
        name: "Twin".into(),
        endpoint: "twin".into(),
        folder: dest.join(".").to_string_lossy().into_owned(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![main, twin],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.live()[0].state = State::Busy;
    engine.live()[1].state = State::Running;
    let list = [(2, "Imported".to_string())];
    let error = engine.import_mod_files_held("main", &source, &list, true).unwrap_err();
    assert!(error.contains("Stop Twin"), "{error}");
    assert_eq!(fs::read_dir(&dest).unwrap().count(), 0);
    assert_eq!(engine.server(0).unwrap().mods, [1]);
    assert_eq!(engine.state_of(1), Some(State::Running));
    for bad in ["", "relative"] {
        bad.clone_into(&mut engine.config().servers[0].folder);
        let error = engine.import_mod_files_held("main", &source, &list, true).unwrap_err();
        assert!(error.contains("absolute"), "{error}");
    }
}

#[test]
fn mod_file_import_does_not_publish_config_if_saving_fails() {
    let root = TestDir::new("hub-mod-import-save");
    let make = |id: &str, number| {
        let server = Server {
            endpoint: id.into(),
            folder: root.join(id).to_string_lossy().into_owned(),
            mods: vec![number],
            ..Server::default()
        };
        let payload = server.mods_dir().join(format!("{number}_payload"));
        fs::create_dir_all(&payload).unwrap();
        fs::write(payload.join("mod.pak"), "payload").unwrap();
        let library = mods::library_path(&server);
        fs::create_dir_all(library.parent().unwrap()).unwrap();
        let record = serde_json::json!({"details":{"iD":number}, "installedFile":{"iD":number + 100}, "pathOnDisk":format!("83374/{number}_payload")});
        fs::write(library, serde_json::json!({"installedMods":[record]}).to_string()).unwrap();
        server
    };
    let source = make("source", 2);
    let main = make("dest", 1);
    let library = mods::library_path(&main);
    let before = fs::read(&library).unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![main.clone()],
            ..Config::default()
        },
        false,
    );
    engine.fail_saves.store(true, Ordering::SeqCst);
    engine.live()[0].state = State::Busy;
    let error = engine
        .import_mod_files_held("dest", Path::new(&source.folder), &[(2, "Imported".into())], true)
        .unwrap_err();
    assert!(error.contains("library was restored"), "{error}");
    assert_eq!(engine.server(0).unwrap().mods, [1]);
    assert_eq!(fs::read(library).unwrap(), before);
    assert!(!main.mods_dir().join("2_payload").exists());
}

#[test]
fn taking_on_a_copied_installs_explicit_empty_mod_list_does_not_keep_old_selection() {
    let root = TestDir::new("hub-copy-empty-mods");
    let dest = Server {
        endpoint: "dest".into(),
        folder: root.join("dest").to_string_lossy().into_owned(),
        mods: vec![42],
        passive_mods: vec![42],
        dev_mods: vec![42],
        ..Server::default()
    };
    fs::create_dir_all(dest.ini_dir()).unwrap();
    fs::write(dest.ini_dir().join("GameUserSettings.ini"), "").unwrap();
    let source = root.join("source");
    let profile = source.join("Profile");
    fs::create_dir_all(&profile).unwrap();
    fs::write(profile.join("modInfos.json"), r#"[{"ProjectId":"42","IsSelected":false}]"#).unwrap();
    fs::write(profile.join("serverProfil.json"), "{}").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![dest.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    assert!(engine.adopt_imported_settings(&dest, Some(&source)));
    let updated = engine.server(0).unwrap();
    assert!(updated.mods.is_empty() && updated.passive_mods.is_empty() && updated.dev_mods.is_empty());
    assert!(!launch::arguments(&updated).contains("-mods="));
    assert!(!launch::arguments(&updated).contains("-NoBattlEye"));
}

#[test]
fn sync_rechecks_target_identity_and_each_targets_current_lock() {
    let ephemeral = Server {
        endpoint: "gone".into(),
        mods: vec![9],
        ..Server::default()
    };
    let source = Server {
        endpoint: "source".into(),
        mods: vec![1],
        ..Server::default()
    };
    let target = Server {
        endpoint: "target".into(),
        mods: vec![2],
        ..Server::default()
    };
    let other = Server {
        endpoint: "other".into(),
        mods: vec![3],
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![ephemeral, source, target, other],
            lock_while_running: true,
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let chosen = ["gone".to_string(), "target".to_string(), "other".to_string()];
    engine.remove_server(0).unwrap();
    engine.live()[1].state = State::Running;
    assert_eq!(engine.sync_mod_lists("source", &chosen, Some("source"), true), (1, 0, 2));
    assert_eq!(
        engine.server(0).unwrap().mods,
        [1],
        "not sent to the server that inherited the removed index"
    );
    assert_eq!(
        engine.server(1).unwrap().mods,
        [2],
        "the displayed source's unlock doesn't unlock the running target"
    );
    assert_eq!(engine.server(2).unwrap().mods, [1], "the stopped target is updated");
    assert_eq!(engine.sync_mod_lists("source", &chosen[1..2], Some("target"), true), (1, 0, 0));
    assert_eq!(engine.server(1).unwrap().mods, [1]);
}

#[test]
fn no_update_rollback_or_import_begins_during_a_settings_write() {
    let root = TestDir::new("hub-settings-write");
    let folder = root.join("install").to_string_lossy().into_owned();
    let steamcmd = root.join("steamcmd.exe");
    fs::create_dir_all(&root).unwrap();
    fs::write(&steamcmd, "x").unwrap();
    let a = Server {
        name: "a".into(),
        endpoint: "a".into(),
        folder: folder.clone(),
        ..Server::default()
    };
    let b = Server {
        name: "b".into(),
        endpoint: "b".into(),
        folder,
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![a, b],
            steamcmd_path: steamcmd.to_string_lossy().into_owned(),
            ..Config::default()
        },
        false,
    );
    engine.fail_saves.store(true, Ordering::SeqCst);
    // It was running when the upload marked it, and has stopped since.
    engine.live()[0].state = State::Running;
    let (held, _) = engine.hold_for_settings(0, "a").unwrap();
    engine.live()[0].state = State::Stopped;
    assert!(engine.update_as(0, None, false, None).is_err(), "no update");
    engine.rollback(0, "1234".into(), false);
    assert_eq!(engine.state_of(0), Some(State::Stopped), "no rollback");
    let source = root.join("source");
    fs::create_dir_all(source.join("ShooterGame")).unwrap();
    fs::write(source.join("ShooterGame").join("x.txt"), "x").unwrap();
    engine.import_files(&engine.server(0).unwrap().endpoint, source, false).unwrap_err();
    assert_eq!(engine.state_of(0), Some(State::Stopped), "no import");
    engine.release_settings(&held);
    // A copy of settings into the install gives its other servers back even when it panics.
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _sharing = engine.hold_sharing_until_dropped(0).unwrap();
        assert_eq!(engine.state_of(1), Some(State::Busy));
        panic!("the copy went wrong");
    }));
    assert!(panicked.is_err());
    assert_eq!(engine.state_of(1), Some(State::Stopped), "given back after a panic");
}

#[test]
fn remove_all_mods_changes_nothing_when_refused() {
    let root = TestDir::new("hub-mods-remove-all");
    let folder = root.join("install").to_string_lossy().into_owned();
    let a = Server {
        name: "a".into(),
        endpoint: "a".into(),
        folder: folder.clone(),
        mods: vec![1],
        disabled_mods: vec![1],
        ..Server::default()
    };
    let b = Server {
        name: "b".into(),
        endpoint: "b".into(),
        folder,
        ..Server::default()
    };
    fs::create_dir_all(a.mods_dir().join("1_mine")).unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![a, b],
            ..Config::default()
        },
        false,
    );
    engine.fail_saves.store(true, Ordering::SeqCst);
    // Stopped, but a backup is reading its files.
    engine.live()[0].backing_up = true;
    engine.remove_all_mods(0);
    wait_stopped(&engine, 0);
    assert_eq!(engine.server(0).unwrap().mods, [1], "a refused removal keeps the list");
    engine.live()[0].backing_up = false;
    // The install is busy with the other profile.
    engine.live()[1].state = State::Busy;
    engine.remove_all_mods(0);
    wait_stopped(&engine, 0);
    assert_eq!(engine.server(0).unwrap().mods, [1], "and so does one the install refuses");
    assert!(engine.server(0).unwrap().mods_dir().join("1_mine").is_dir());
    engine.live()[1].state = State::Stopped;
    engine.remove_all_mods(0);
    wait_stopped(&engine, 0);
    let server = engine.server(0).unwrap();
    assert!(server.mods.is_empty() && server.disabled_mods.is_empty());
    assert!(!server.mods_dir().join("1_mine").exists());
}

#[test]
fn an_update_that_cant_get_steamcmd_is_refused_not_queued() {
    let server = Server {
        folder: "C:/hub-test-no-steamcmd".into(),
        endpoint: "a".into(),
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![server],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    assert!(
        engine.update_as(0, Some("a"), false, None).unwrap_err().contains("SteamCMD"),
        "nothing will run it, so it isn't queued"
    );
    assert_eq!(engine.live()[0].state, State::Stopped);
}

#[test]
fn a_queued_update_reports_to_whoever_asked() {
    // Any file stands in for SteamCMD, as nothing here runs it.
    let steamcmd = std::env::current_exe().unwrap().to_string_lossy().into_owned();
    let servers = vec![
        Server {
            folder: "C:/hub-q-a".into(),
            endpoint: "a".into(),
            ..Server::default()
        },
        Server {
            folder: "C:/hub-q-b".into(),
            endpoint: "b".into(),
            ..Server::default()
        },
    ];
    let engine = Engine::new(
        Config {
            servers,
            steamcmd_path: steamcmd,
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.live()[1].state = State::Updating;
    let (done, result) = mpsc::channel();
    assert_eq!(engine.update_as(0, Some("a"), false, Some(done)), Ok(Outcome::Queued));
    assert!(engine.update_pending("a"));
    assert!(result.try_recv().is_err(), "nothing is heard before its own job");
    assert_eq!(engine.take_waiters("b").len(), 0, "another server's update isn't this one");
    let bound = engine.take_waiters("a");
    assert_eq!(bound.len(), 1, "the queue's turn binds the waiter to the job that runs then");
    bound[0].send(false).unwrap();
    assert_eq!(result.try_recv(), Ok(false), "the queued update's own result arrives");
    lock(&engine.queue).clear();
    engine.live()[1].state = State::Stopped;
    assert!(!engine.update_pending("a"), "an update the queue dropped is seen as gone");
}

#[test]
fn a_queued_update_never_hears_the_job_already_running() {
    let steamcmd = std::env::current_exe().unwrap().to_string_lossy().into_owned();
    let servers = vec![Server {
        folder: "C:/hub-o-a".into(),
        endpoint: "a".into(),
        ..Server::default()
    }];
    let engine = Engine::new(
        Config {
            servers,
            steamcmd_path: steamcmd,
            no_save: true,
            ..Config::default()
        },
        false,
    );
    // The server's own first update is running; this request queues behind it.
    engine.live()[0].state = State::Updating;
    let (done, result) = mpsc::channel();
    assert_eq!(engine.update_as(0, Some("a"), false, Some(done)), Ok(Outcome::Queued));
    // The first job ends. Its thread tells only the senders it was given, never the id's waiters.
    engine.live()[0].state = State::Stopped;
    assert!(result.try_recv().is_err(), "the first job's result is not this request's");
    assert_eq!(lock(&engine.update_waiters).len(), 1, "still waiting for its own turn");
    // Its own turn: refused here, as the server was started meanwhile, and it hears that.
    engine.live()[0].state = State::Running;
    lock(&engine.queue).clear();
    assert!(engine.update_queued(0, Some("a"), false, engine.take_waiters("a")).is_err());
    assert_eq!(result.try_recv(), Ok(false));
}

#[test]
fn the_loader_flag_alone_is_no_process_to_end() {
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                endpoint: "a".into(),
                ..Server::default()
            }],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.live()[0].state = State::Running;
    engine.live()[0].on_loader = true;
    assert_eq!(
        engine.kill_as(0, "a"),
        Ok(Killed::NoProcess),
        "neither the loader's game nor a process was found"
    );
}

#[test]
fn a_sweep_keeps_the_wait_of_an_update_still_queued() {
    let steamcmd = std::env::current_exe().unwrap().to_string_lossy().into_owned();
    let servers = vec![
        Server {
            folder: "C:/hub-s-a".into(),
            endpoint: "a".into(),
            ..Server::default()
        },
        Server {
            folder: "C:/hub-s-b".into(),
            endpoint: "b".into(),
            ..Server::default()
        },
    ];
    let engine = Engine::new(
        Config {
            servers,
            steamcmd_path: steamcmd,
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.live()[1].state = State::Updating;
    let (done, result) = mpsc::channel();
    assert_eq!(engine.update_as(0, Some("a"), false, Some(done)), Ok(Outcome::Queued));
    // Dropping waiting starts sweeps the waiters too, but this update is still in line.
    engine.cancel_queued(false);
    assert!(result.try_recv().is_err(), "its wait goes on");
    assert_eq!(lock(&engine.update_waiters).len(), 1);
}

#[test]
fn cancelling_a_queued_update_ends_its_wait() {
    let steamcmd = std::env::current_exe().unwrap().to_string_lossy().into_owned();
    let servers = vec![
        Server {
            folder: "C:/hub-c-a".into(),
            endpoint: "a".into(),
            ..Server::default()
        },
        Server {
            folder: "C:/hub-c-b".into(),
            endpoint: "b".into(),
            ..Server::default()
        },
    ];
    let engine = Engine::new(
        Config {
            servers,
            steamcmd_path: steamcmd,
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.live()[1].state = State::Updating;
    let (first, first_result) = mpsc::channel();
    assert_eq!(engine.update_as(0, Some("a"), false, Some(first)), Ok(Outcome::Queued));
    engine.cancel_waiting(0);
    assert_eq!(first_result.try_recv(), Ok(false), "a server taken out of the line");
    let (second, second_result) = mpsc::channel();
    assert_eq!(engine.update_as(0, Some("a"), false, Some(second)), Ok(Outcome::Queued));
    engine.cancel_queued(true);
    assert_eq!(second_result.try_recv(), Ok(false), "waiting updates dropped");
    assert!(lock(&engine.update_waiters).is_empty());
}

#[test]
fn concurrent_steamcmd_setups_only_promise_the_one_that_started() {
    let engine = Engine::new(
        Config {
            no_save: true,
            ..Config::default()
        },
        false,
    );
    // One download is under way, so a second request's work would be dropped and isn't promised.
    engine.steamcmd_setup.store(true, Ordering::Relaxed);
    let (told, heard) = mpsc::channel();
    assert!(!engine.start_steamcmd_setup(move |ready| told.send(ready).unwrap()));
    assert_eq!(heard.try_recv(), Ok(false), "its work is called off at once");
}

#[test]
fn a_queued_update_refused_when_its_turn_comes_tells_whoever_asked() {
    let steamcmd = std::env::current_exe().unwrap().to_string_lossy().into_owned();
    let servers = vec![
        Server {
            folder: "C:/hub-r-a".into(),
            endpoint: "a".into(),
            ..Server::default()
        },
        Server {
            folder: "C:/hub-r-b".into(),
            endpoint: "b".into(),
            ..Server::default()
        },
    ];
    let engine = Engine::new(
        Config {
            servers,
            steamcmd_path: steamcmd,
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.live()[1].state = State::Updating;
    let (done, result) = mpsc::channel();
    assert_eq!(engine.update_as(0, Some("a"), false, Some(done)), Ok(Outcome::Queued));
    // By its turn the server was started, so the queue's update of it is refused.
    lock(&engine.queue).clear();
    engine.live()[1].state = State::Stopped;
    engine.live()[0].state = State::Running;
    assert!(engine.update_queued(0, Some("a"), false, engine.take_waiters("a")).is_err());
    assert_eq!(result.try_recv(), Ok(false), "the wait ends with the refusal");
    assert!(lock(&engine.update_waiters).is_empty(), "nothing is left waiting");
}

#[test]
fn a_force_stop_with_no_process_says_nothing_was_ended() {
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                endpoint: "a".into(),
                ..Server::default()
            }],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.live()[0].state = State::Starting;
    assert_eq!(engine.kill_as(0, "a"), Ok(Killed::NoProcess));
    assert!(engine.live()[0].cancel.load(Ordering::Relaxed), "the start is called off");
}

#[test]
fn remove_all_mods_keeps_the_list_when_the_mods_folder_cannot_be_read() {
    let root = TestDir::new("hub-mods-unreadable");
    let a = Server {
        name: "a".into(),
        endpoint: "a".into(),
        folder: root.join("install").to_string_lossy().into_owned(),
        mods: vec![1],
        ..Server::default()
    };
    // There, but not a folder that can be listed: nothing about it says the mods are gone.
    fs::create_dir_all(a.mods_dir().parent().unwrap()).unwrap();
    fs::write(a.mods_dir(), "not a folder").unwrap();
    assert!(mods::reset_all(&a, &[]).is_err_and(|why| why.contains("couldn't be read")));
    assert!(mods::clean_folder(&a, &[]).is_err());
    let engine = Engine::new(
        Config {
            servers: vec![a],
            ..Config::default()
        },
        false,
    );
    engine.fail_saves.store(true, Ordering::SeqCst);
    engine.remove_all_mods(0);
    wait_stopped(&engine, 0);
    assert_eq!(
        engine.server(0).unwrap().mods,
        [1],
        "the list stays when the folder couldn't be read"
    );
    // A folder that really isn't there has nothing to remove.
    let gone = Server {
        folder: root.join("fresh").to_string_lossy().into_owned(),
        ..engine.server(0).unwrap()
    };
    assert_eq!(mods::reset_all(&gone, &[]), Ok((0, 0)));
}

#[test]
fn remove_all_mods_keeps_the_list_when_the_mods_folder_is_not_the_servers() {
    let root = TestDir::new("hub-mods-remove-led");
    let a = Server {
        name: "a".into(),
        endpoint: "a".into(),
        folder: root.join("install").to_string_lossy().into_owned(),
        mods: vec![1],
        ..Server::default()
    };
    let outside = root.join("outside");
    fs::create_dir_all(outside.join("1_theirs")).unwrap();
    fs::create_dir_all(a.mods_dir().parent().unwrap()).unwrap();
    if !crate::paths::junction(&a.mods_dir(), &outside) {
        eprintln!("skipped: couldn't make a junction");
        return;
    }
    let engine = Engine::new(
        Config {
            servers: vec![a],
            ..Config::default()
        },
        false,
    );
    engine.fail_saves.store(true, Ordering::SeqCst);
    engine.remove_all_mods(0);
    wait_stopped(&engine, 0);
    assert_eq!(engine.server(0).unwrap().mods, [1], "nothing could be deleted, so the list stays");
    assert!(outside.join("1_theirs").is_dir());
    fs::remove_dir(engine.server(0).unwrap().mods_dir()).unwrap();
}

/// What a SteamCMD that can't log in prints before it fails.
const NO_LOGIN: &str = "echo [  0%%] Checking for available updates...\r\necho [----] Verifying installation...\r\necho Connecting anonymously to Steam Public...\r\necho Waiting for client config...FAILED (No Connection)\r\n";

#[cfg(windows)]
#[test]
fn a_steam_login_that_fails_leaves_the_install_startable() {
    let (root, server, engine) = direct_update("eng201-login", NO_LOGIN);
    assert!(engine.update_blocking(0, &server, false), "no file was touched, so it may start");
    assert!(!steam::needs_repair(Path::new(&server.folder)) && !engine.live()[0].partly_updated);
    fs::remove_dir_all(root).unwrap();
    // Nor does looking over the install, before anything is downloaded.
    let (root, server, engine) = direct_update(
        "eng201-check",
        "echo  Update state (0x5) verifying install, progress: 42.17 (5000 / 12000)\r\n",
    );
    assert!(engine.update_blocking(0, &server, false));
    fs::remove_dir_all(root).unwrap();
    // What was touched is seen on the drive, as steps shorter than the 2 seconds between its lines are never printed.
    let (root, server, engine) = direct_update(
        "eng201-commit",
        "echo  Update state (0x61) downloading, progress: 99.98 (5000 / 12000)\r\necho x>\"%~dp0..\\new.dll\"\r\n",
    );
    assert!(!engine.update_blocking(0, &server, false));
    assert!(steam::needs_repair(Path::new(&server.folder)));
    fs::remove_dir_all(root).unwrap();
}

/// What SteamCMD's file check does with a damaged file, before its first line about it: it takes the file away.
#[cfg(windows)]
const TAKES_AWAY: &str =
    "del \"%~dp0..\\game.dll\"\r\necho  Update state (0x5) verifying install, progress: 5.07 (623846807 / 12311872511)\r\n";

#[cfg(windows)]
#[test]
fn a_file_check_stopped_after_it_took_a_file_away_holds_the_start() {
    let (root, server, _) = direct_update("eng201-taken", TAKES_AWAY);
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            steamcmd_path: root.join("tools").join("steamcmd.bat").display().to_string(),
            update_retries: 1,
            shared_cache: false,
            no_save: true,
            ..Config::default()
        },
        false,
    );
    fs::write(root.join("game.dll"), "damaged").unwrap();
    assert!(!engine.update_blocking(0, &server, true), "a file of the game is missing");
    assert!(steam::needs_repair(&root) && engine.live()[0].partly_updated);
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn a_shared_download_a_file_check_took_a_file_from_is_not_complete_until_steam_puts_it_back() {
    let (root, cache, folder, server, engine) = update_fixture("eng201-cache");
    let tools = root.join("tools");
    fs::create_dir_all(&tools).unwrap();
    let steamcmd = tools.join("steamcmd.bat");
    engine.config().steamcmd_path = steamcmd.display().to_string();
    let game = cache.join("game.dll");
    fs::write(
        cache.join("Manifest_NonUFSFiles_Win64.txt"),
        "game.dll\t2026-11-14T20:13:39.875Z\r\n",
    )
    .unwrap();
    fs::write(cache.join("Manifest_UFSFiles_Win64.txt"), "").unwrap();
    // Steam's record still says fully installed, and only a file check looks for the missing file.
    let failing = format!(
        "@echo off\r\nif \"%~1\"==\"+login\" exit /b 0\r\n{}exit /b 1\r\n",
        TAKES_AWAY.replace("game.dll", "UpdateCache\\game.dll")
    );
    fs::write(tools.join("appinfo.vdf"), TEST_STEAM_APP_INFO).unwrap();
    let mending = "@echo off\r\nif \"%~1\"==\"+login\" (type \"%~dp0appinfo.vdf\" & exit /b 0)\r\necho %* | %SystemRoot%\\System32\\find.exe \"validate\" >nul && echo mended>\"%~dp0..\\UpdateCache\\game.dll\"\r\necho Success! App '2430930' fully installed.\r\n";
    for way in ["check", "ahead", "update"] {
        fs::write(&game, "damaged").unwrap();
        fs::write(&steamcmd, &failing).unwrap();
        assert!(steam::download_complete(&cache), "{way}");
        match way {
            "check" => {
                engine.validate_cache();
                assert!(within(Duration::from_secs(5), || !engine.cache_busy.load(Ordering::Acquire)));
            }
            "ahead" => assert!(!engine.fetch_ahead(0, &cache, Some("6"))),
            _ => assert!(!{
                engine.update_blocking(0, &server, true);
                folder.join("game.dll").exists()
            }),
        }
        assert!(!game.exists(), "{way}: {:?}", lock(&engine.toasts));
        assert!(
            !steam::download_complete(&cache),
            "{way}: it would be copied to servers with a file missing"
        );
        fs::write(&steamcmd, mending).unwrap();
        assert!(engine.fetch_ahead(0, &cache, Some("6")), "{way}");
        assert!(
            game.exists() && steam::download_complete(&cache),
            "{way}: without a file check Steam calls it up to date"
        );
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_failure_that_touched_nothing_leaves_the_shared_download_complete() {
    let (root, cache, _, _, engine) = update_fixture("eng201-cache-whole");
    let steamcmd = root.join("tools").join("steamcmd.bat");
    fs::create_dir_all(steamcmd.parent().unwrap()).unwrap();
    engine.config().steamcmd_path = steamcmd.display().to_string();
    fs::write(
        cache.join("Manifest_NonUFSFiles_Win64.txt"),
        "Engine/game.dll\t2026-11-14T20:13:39.875Z\r\n",
    )
    .unwrap();
    fs::write(cache.join("Manifest_UFSFiles_Win64.txt"), "").unwrap();
    fs::write(&steamcmd, format!("@echo off\r\n{NO_LOGIN}echo Waiting for user info...OK\r\necho  Update state (0x61) downloading, progress: 42.17 (5000 / 12000)\r\necho Error! App '2430930' state is 0x6 after update job.\r\nexit /b 1\r\n")).unwrap();
    assert!(!engine.fetch_ahead(0, &cache, Some("6")));
    assert!(!steam::needs_repair(&cache) && steam::download_complete(&cache));
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn a_download_whose_mark_cant_be_removed_is_never_counted_against_it() {
    use std::os::windows::fs::OpenOptionsExt;
    let (root, cache, _, _, engine) = update_fixture("eng201-cache-mark");
    let steamcmd = root.join("tools").join("steamcmd.bat");
    fs::create_dir_all(steamcmd.parent().unwrap()).unwrap();
    engine.config().steamcmd_path = steamcmd.display().to_string();
    fs::write(steamcmd.with_file_name("appinfo.vdf"), TEST_STEAM_APP_INFO).unwrap();
    fs::write(&steamcmd, "@echo off\r\nif \"%~1\"==\"+login\" (type \"%~dp0appinfo.vdf\" & exit /b 0)\r\necho  Update state (0x5) verifying install, progress: 42.17 (5000 / 12000)\r\necho Success! App '2430930' fully installed.\r\n").unwrap();
    steam::mark_repair(&cache).unwrap();
    // Open in another program, which lets it be read but not deleted.
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(cache.join("hub-repair-needed.txt"))
        .unwrap();
    for _ in 0..3 {
        assert!(!engine.fetch_ahead(0, &cache, Some("6")));
    }
    assert!(cache.join("Engine").join("game.dll").is_file(), "a whole download was thrown away");
    assert!(
        lock(&engine.toasts).iter().any(|toast| toast.contains("mark")),
        "{:?}",
        lock(&engine.toasts)
    );
    drop(held);
    assert!(engine.fetch_ahead(0, &cache, Some("6")));
    assert!(steam::download_complete(&cache));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn after_a_failed_download_the_servers_waiting_their_turn_stay_up() {
    for shared in [true, false] {
        let (root, server, _) = direct_update(if shared { "eng205-shared" } else { "eng205-direct" }, NO_LOGIN);
        let servers: Vec<Server> = ["a", "b", "c", "d"]
            .map(|id| Server {
                name: id.into(),
                endpoint: id.into(),
                folder: if id == "a" {
                    server.folder.clone()
                } else {
                    root.join(id).display().to_string()
                },
                ..server.clone()
            })
            .to_vec();
        let steamcmd = root.join("tools").join("steamcmd.bat").display().to_string();
        let all = std::env::temp_dir().join(format!("hub-eng205-all-{}", crate::config::new_id()));
        let engine = Engine::new(
            Config {
                servers: servers.clone(),
                steamcmd_path: steamcmd,
                servers_folder: all.display().to_string(),
                update_retries: 1,
                shared_cache: shared,
                no_save: true,
                ..Config::default()
            },
            false,
        );
        // b waits its turn, c already goes down with this one, and d is restarted by something else.
        engine.live()[1].state = State::Running;
        engine.live()[2].state = State::Stopping;
        engine.live()[3].state = State::Stopping;
        engine.live()[3].stop_after = Some(After::QueueRestart);
        for (entry, server) in engine.live().iter_mut().zip(&servers).skip(1) {
            // Where each keeps its files is known, so none of them rules the shared download out.
            entry.applied_line = launch::arguments(server);
            entry.recovery_run = RunFiles::capture(server, &entry.applied_line);
            entry.run_binds = Some(launch::effective(server));
        }
        lock(&engine.turn_stops).insert("c".into());
        lock(&engine.pending_restarts).extend([1, 2, 3]);
        lock(&engine.update_line)
            .waiting
            .extend([(1, "b".to_string(), TurnPlan::Update(5)), (3, "d".to_string(), TurnPlan::Update(5))]);
        assert_eq!(engine.shared_cache().unwrap().is_some(), shared);
        engine.update_blocking(0, &servers[0], false);
        assert!(lock(&engine.update_line).waiting.is_empty(), "shared {shared}: no more turns");
        assert_eq!(
            *lock(&engine.pending_restarts),
            [3],
            "shared {shared}: only the restart that isn't Update all's is left"
        );
        assert_eq!(engine.state_of(1), Some(State::Running));
        assert!(engine.live()[1].log.iter().any(|line| line.contains("called off")));
        assert!(
            lock(&engine.turn_stops).contains("c"),
            "one going down comes back without the update"
        );
        fs::remove_dir_all(root).unwrap();
        let _ = fs::remove_dir_all(all);
    }
}

#[test]
fn a_turn_never_takes_away_the_restart_of_a_server_already_stopping() {
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                endpoint: "a".into(),
                ..Server::default()
            }],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    // Restart all is stopping it as Update all's turn for it comes.
    engine.live()[0].state = State::Stopping;
    engine.live()[0].stop_after = Some(After::QueueRestart);
    lock(&engine.pending_restarts).push(0);
    assert!(engine.begin_turn(&[(0, "a".into(), TurnPlan::Update(5))]).is_empty());
    assert_eq!(*lock(&engine.pending_restarts), [0], "or nothing would start it again");
}

#[test]
fn a_failed_download_ahead_is_reported_once() {
    let root = TestDir::new("hub-eng206");
    let folder = root.join("UpdateCache");
    let servers = vec![
        Server {
            name: "a".into(),
            endpoint: "a".into(),
            ..Server::default()
        },
        Server {
            name: "b".into(),
            endpoint: "b".into(),
            ..Server::default()
        },
    ];
    let engine = Engine::new(
        Config {
            servers,
            update_retries: 1,
            steamcmd_path: root.join("missing.exe").to_string_lossy().into_owned(),
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.config().servers_folder = root.display().to_string();
    assert!(!engine.fetch_ahead(0, &folder, Some("1")));
    assert_eq!(bad_toasts(&engine), 1, "nobody reads the console of an unattended server");
    assert!(!engine.fetch_ahead(1, &folder, Some("1")));
    assert_eq!(bad_toasts(&engine), 1, "once for the streak, whichever server tries");
}

#[cfg(windows)]
#[test]
fn a_download_that_never_began_never_throws_the_cache_away() {
    let root = TestDir::new("hub-eng208");
    let folder = root.join("UpdateCache");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("game.dll"), "15 GB").unwrap();
    let steamcmd = root.join("steamcmd.bat");
    let script = |lines: &str| {
        fs::write(
            &steamcmd,
            format!("@echo off\r\n{lines}echo Error! App '2430930' state is 0x6 after update job.\r\nexit /b 1\r\n"),
        )
        .unwrap()
    };
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                endpoint: "a".into(),
                ..Server::default()
            }],
            update_retries: 1,
            steamcmd_path: steamcmd.to_string_lossy().into_owned(),
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.config().servers_folder = root.display().to_string();
    script(NO_LOGIN);
    for _ in 0..2 {
        assert!(!engine.fetch_ahead(0, &folder, Some("1")));
    }
    assert!(
        folder.join("game.dll").is_file(),
        "Steam couldn't be reached, which says nothing about what it holds"
    );
    script("echo  Update state (0x5) verifying install, progress: 42.17 (5000 / 12000)\r\n");
    for _ in 0..2 {
        assert!(!engine.fetch_ahead(0, &folder, Some("1")));
    }
    assert!(!folder.join("game.dll").exists(), "a damaged one still starts again");
}

#[cfg(windows)]
#[test]
fn a_check_of_the_shared_download_can_be_stopped() {
    let root = TestDir::new("hub-eng206-check");
    fs::create_dir_all(&root).unwrap();
    let steamcmd = root.join("steamcmd.bat");
    fs::write(&steamcmd, "@echo off\r\nping -n 25 127.0.0.1 >nul\r\n").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                endpoint: "a".into(),
                ..Server::default()
            }],
            servers_folder: root.display().to_string(),
            update_retries: 1,
            steamcmd_path: steamcmd.to_string_lossy().into_owned(),
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.validate_cache();
    assert!(within(Duration::from_secs(5), || lock(&engine.toasts)
        .iter()
        .any(|t| t.contains("Checking the shared download"))));
    thread::sleep(Duration::from_millis(300));
    assert!(engine.cache_working());
    engine.stop_cache_work();
    assert!(
        within(Duration::from_secs(8), || !engine.cache_busy.load(Ordering::Acquire)),
        "nothing but Task Manager could end it"
    );
    assert!(within(Duration::from_secs(5), || lock(&engine.toasts)
        .iter()
        .any(|t| t.contains("was stopped"))));
    assert_eq!(bad_toasts(&engine), 0, "asked for, so it is no failure");
    assert!(!engine.cache_working());
    thread::sleep(Duration::from_millis(300));
}

#[test]
fn an_update_before_a_start_waits_for_a_backup_only_so_long() {
    let (root, server, engine) = direct_update("eng206-backup", NO_LOGIN);
    engine.live()[0].backing_up = true;
    let (done, result) = mpsc::channel();
    let worker = engine.clone();
    thread::spawn(move || done.send(worker.update_blocking(0, &server, false)));
    assert_eq!(
        result.recv_timeout(Duration::from_secs(5)),
        Ok(false),
        "the queue behind it would wait for ever"
    );
    assert!(
        engine.live()[0].backing_up && engine.state_of(0) == Some(State::Stopped),
        "nothing began"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn an_update_of_a_running_server_is_refused_at_once() {
    let (root, server, _) = direct_update("eng228", "");
    let steamcmd = root.join("tools").join("steamcmd.bat").display().to_string();
    let servers = vec![
        Server {
            endpoint: "a".into(),
            ..server
        },
        Server {
            endpoint: "b".into(),
            ..Server::default()
        },
    ];
    let engine = Engine::new(
        Config {
            servers,
            steamcmd_path: steamcmd,
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.live()[0].state = State::Running;
    engine.live()[1].state = State::Updating;
    assert!(
        engine.update_as(0, Some("a"), false, None).is_err_and(|why| why.contains("Stop ")),
        "it would only be refused at its turn"
    );
    assert!(lock(&engine.queue).is_empty());
    engine.live()[0].state = State::Stopped;
    assert_eq!(engine.update_as(0, Some("a"), false, None), Ok(Outcome::Queued));
    fs::remove_dir_all(root).unwrap();
}

/// Stopped servers with a world each, on installs of their own, whose backups go to `backups`.
fn with_worlds(name: &str, ids: &[&str]) -> (PathBuf, Arc<Engine>) {
    let root = std::env::temp_dir().join(format!("hub-{name}-{}", crate::config::new_id()));
    let servers: Vec<Server> = ids
        .iter()
        .map(|id| {
            let server = Server {
                name: id.to_string(),
                endpoint: id.to_string(),
                map: "TheIsland_WP".into(),
                folder: root.join(id).display().to_string(),
                backup_dir: root.join("backups").join(id).display().to_string(),
                ..Server::default()
            };
            fs::create_dir_all(server.win64()).unwrap();
            fs::write(server.server_exe(), "").unwrap();
            fs::create_dir_all(server.saves_dir()).unwrap();
            fs::write(server.saves_dir().join("TheIsland_WP.ark"), "world").unwrap();
            server
        })
        .collect();
    let steamcmd = root.join("steamcmd.bat");
    // Ends with what SteamCMD says, as one that ends without a word keeps the tests that wait for it longer.
    fs::write(
        &steamcmd,
        format!("@echo off\r\n{NO_LOGIN}echo Error! App '2430930' state is 0x6 after update job.\r\nexit /b 1\r\n"),
    )
    .unwrap();
    let engine = Engine::new(
        Config {
            servers,
            steamcmd_path: steamcmd.display().to_string(),
            update_retries: 1,
            shared_cache: false,
            no_save: true,
            ..Config::default()
        },
        false,
    );
    (root, engine)
}

fn archives(engine: &Engine, index: usize) -> usize {
    fs::read_dir(engine.server(index).unwrap().backups_dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| backup::is_archive(&entry.path()))
        .count()
}

#[test]
fn servers_waiting_to_update_are_backed_up_meanwhile_and_not_again() {
    let (root, engine) = with_worlds("log06", &["now", "next", "third", "running"]);
    engine.live()[0].state = State::Updating;
    engine.live()[3].state = State::Running;
    lock(&engine.queue).extend([Queued::Update(1, false), Queued::UpdateStart(2, 0), Queued::Update(3, false)]);
    engine.back_up_ahead();
    assert!(
        within(Duration::from_secs(20), || engine.live().iter().all(|entry| !entry.backing_up)
            && archives(&engine, 1) + archives(&engine, 2) == 2),
        "both while the other one updates"
    );
    assert_eq!(
        (engine.state_of(1), engine.state_of(2), engine.state_of(3)),
        (Some(State::Stopped), Some(State::Stopped), Some(State::Running)),
        "nothing is stopped or held for it"
    );
    assert_eq!(archives(&engine, 3), 0);
    engine.back_up_ahead();
    assert!(engine.live().iter().all(|entry| !entry.backing_up), "once each");
    // Its turn makes no second backup, as the first still holds it all.
    engine.live()[0].state = State::Stopped;
    let server = engine.server(1).unwrap();
    engine.update_blocking(1, &server, false);
    assert_eq!(archives(&engine, 1), 1);
    assert!(engine.live()[1].log.iter().any(|line| line.contains("Using the backup made while")));
    // One whose world changed since is backed up as before.
    let server = engine.server(2).unwrap();
    fs::write(server.saves_dir().join("TheIsland_WP.ark"), "another world").unwrap();
    thread::sleep(Duration::from_millis(1100));
    engine.update_blocking(2, &server, false);
    assert_eq!(archives(&engine, 2), 2, "no update without its backup");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_next_in_line_backs_up_as_its_turn_begins() {
    let (root, engine) = with_worlds("log06-idle", &["a"]);
    lock(&engine.queue).push_back(Queued::Update(0, false));
    engine.back_up_ahead();
    assert!(
        !engine.live()[0].backing_up && engine.live()[0].update_backup.is_none(),
        "with nothing to wait for, its turn is now"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn profiles_sharing_an_install_are_not_backed_up_ahead() {
    let (root, engine) = with_worlds("log06-twin", &["a", "b", "c"]);
    let folder = engine.server(1).unwrap().folder;
    engine.config().servers[2].folder = folder;
    engine.live()[0].state = State::Updating;
    lock(&engine.queue).push_back(Queued::UpdateStart(2, 0));
    engine.back_up_ahead();
    assert!(within(Duration::from_secs(5), || !engine.live()[2].backing_up));
    assert_eq!(archives(&engine, 2), 0, "the update of its twin would wait for it");
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn progress_lines_stay_out_of_hub_log() {
    let mark = format!("{}", std::process::id());
    let (root, server, _) = direct_update(
        "log10",
        &format!("echo  Update state (0x61) downloading, progress: 42.17 ({mark}77 / 99999999999)\r\necho Logging in user {mark}88\r\n"),
    );
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                name: format!("log10-{mark}"),
                ..server.clone()
            }],
            steamcmd_path: root.join("tools").join("steamcmd.bat").display().to_string(),
            update_retries: 1,
            shared_cache: false,
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.update_blocking(0, &server, false);
    assert!(
        engine.live()[0].log.iter().any(|line| line.contains(&format!("({mark}77"))),
        "the console shows it"
    );
    flush_app_log();
    let log = fs::read_to_string(app_log_path()).unwrap_or_default();
    assert!(log.contains(&format!("user {mark}88")), "what it says besides is logged");
    assert!(!log.contains(&format!("({mark}77")), "a line every two seconds buries the rest");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_copy_from_the_shared_download_is_logged() {
    let (root, engine) = updated_with_mod_reset("log19");
    assert_eq!(noted(&engine, "Copied "), 1, "{:?}", engine.live()[0].log);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_server_without_mods_reports_no_mods_left() {
    let (root, engine) = updated_with_mod_reset("dif106");
    assert_eq!(noted(&engine, "weren't cleared"), 0, "it has no mods the game fetches");
    fs::remove_dir_all(root).unwrap();
}

/// A server without mods, just updated from the shared download with mods fetched afresh after updates.
fn updated_with_mod_reset(name: &str) -> (PathBuf, Arc<Engine>) {
    let (root, _, folder, server, _) = update_fixture(name);
    fs::remove_dir_all(folder.join("Engine").join("blocked")).unwrap();
    let server = Server {
        auto_managed_mods: false,
        ..server
    };
    let config = Config {
        servers: vec![server.clone()],
        servers_folder: root.to_string_lossy().into_owned(),
        shared_cache: true,
        update_retries: 1,
        steamcmd_path: root.join("missing.exe").to_string_lossy().into_owned(),
        redownload_mods_after_update: true,
        no_save: true,
        ..Config::default()
    };
    let engine = Engine::new(config, false);
    engine.remember_download(&engine.config().update_cache());
    assert!(engine.update_blocking(0, &server, false));
    (root, engine)
}

/// A server whose `work` panics is given back, and that is reported.
fn given_back(id: &str, work: impl FnOnce(&Arc<Engine>, &Path)) {
    let (root, engine) = with_worlds(id, &[id, "other"]);
    lock(&TRIPS).push(id.into());
    work(&engine, &root);
    assert!(
        within(Duration::from_secs(5), || engine.state_of(0) == Some(State::Stopped)),
        "every later update would wait for it"
    );
    assert!(
        within(Duration::from_secs(5), || bad_toasts(&engine) == 1),
        "{:?}",
        lock(&engine.toasts)
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_update_that_panics_gives_the_server_back() {
    given_back("eng217-update", |engine, _| {
        let (done, result) = mpsc::channel();
        engine.update_as(0, None, false, Some(done)).unwrap();
        assert!(
            within(Duration::from_secs(5), || engine.state_of(0) == Some(State::Stopped)),
            "every later update would wait for it"
        );
        assert_eq!(
            result.recv_timeout(Duration::from_secs(5)),
            Ok(false),
            "whoever waits hears it didn't finish"
        );
    });
}

#[test]
fn a_rollback_that_panics_gives_the_server_back() {
    given_back("eng217-rollback", |engine, _| engine.rollback(0, "123".into(), false));
}

#[test]
fn a_copy_that_panics_gives_the_server_back() {
    given_back("eng217-copy", |engine, root| {
        engine
            .import_files(&engine.server(0).unwrap().endpoint, root.join("other"), false)
            .unwrap();
    });
}

#[test]
fn a_check_that_panics_gives_the_shared_download_back() {
    let (root, engine) = with_worlds("eng217-check", &["a"]);
    engine.config().servers_folder = root.join("all").display().to_string();
    let cache = engine.config().update_cache().to_string_lossy().into_owned();
    lock(&TRIPS).push(cache);
    engine.validate_cache();
    assert!(
        within(Duration::from_secs(5), || !engine.cache_busy.load(Ordering::Acquire)),
        "no update could fetch any more"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_shared_download_is_checked_or_deleted_only_while_nothing_else_uses_it() {
    let (root, engine) = with_worlds("eng223", &["a"]);
    let last = |engine: &Engine| lock(&engine.toasts).back().map(|toast| toast.text.clone()).unwrap_or_default();
    for start in [Engine::validate_cache as fn(&Arc<Engine>), Engine::delete_cache] {
        engine.live()[0].state = State::Installing;
        start(&engine);
        assert_eq!(last(&engine), "Wait for the current update to finish");
        assert!(!engine.cache_busy.load(Ordering::Acquire) && lock(&engine.fetch_began).is_none());
        engine.live()[0].state = State::Stopped;
        engine.cache_busy.store(true, Ordering::Release);
        start(&engine);
        assert_eq!(last(&engine), "The shared download is already being worked on");
        assert!(
            engine.cache_busy.load(Ordering::Acquire) && lock(&engine.fetch_began).is_none(),
            "the work under way keeps it"
        );
        engine.cache_busy.store(false, Ordering::Release);
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_stop_whose_work_panics_leaves_the_server_usable_and_tries_its_start() {
    let (root, engine) = with_worlds("eng110", &["eng110"]);
    engine.config().servers[0].restart_enabled = true;
    engine.config().servers[0].next_wipe = Some(Local::now().date_naive().to_string());
    lock(&TRIPS).push("eng110".into());
    engine.live()[0].state = State::Running;
    assert!(engine.stop_if(0, 0, "", After::Scheduled, |_| true));
    // Its game is gone, which the watch would mark.
    engine.set_state(0, State::Stopped);
    let told = within(Duration::from_secs(15), || noted(&engine, "ended unexpectedly") == 1);
    assert_ne!(
        engine.state_of(0),
        Some(State::Busy),
        "nothing could start it until the app was restarted"
    );
    assert!(told, "{:?}", engine.live()[0].log);
    assert!(
        within(Duration::from_secs(20), || noted(&engine, "start") > 0),
        "the restart it went down for is still tried: {:?}",
        engine.live()[0].log
    );
    engine.cancel_all_starts();
    let _ = fs::remove_dir_all(root);
}

/// A console that lets `quiet` connections go unanswered, then records what it is sent.
#[cfg(windows)]
fn slow_console(world: PathBuf, quiet: usize) -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    console_with(world, quiet, || {})
}

/// `slow_console` that does `at_exit` before it answers that the game will exit.
#[cfg(windows)]
pub(crate) fn console_with(
    world: PathBuf,
    quiet: usize,
    at_exit: impl Fn() + Clone + Send + 'static,
) -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let heard = Arc::new(Mutex::new(Vec::new()));
    let log = heard.clone();
    thread::spawn(move || {
        for stream in listener.incoming().skip(quiet) {
            let Ok(mut stream) = stream else { continue };
            let (world, log, at_exit) = (world.clone(), log.clone(), at_exit.clone());
            thread::spawn(move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| loop {
                    let mut first = [0; 1];
                    if stream.peek(&mut first).unwrap_or(0) == 0 {
                        return;
                    }
                    let (id, body) = read_test_rcon(&mut stream);
                    let login = body == "pw";
                    lock(&log).push(if login { "(login)".to_string() } else { body.clone() });
                    if body == "DoExit" {
                        at_exit();
                    }
                    if body == "SaveWorld" {
                        fs::write(&world, b"saved").unwrap();
                    }
                    if let Some(id) = body.strip_prefix("BanPlayer ") {
                        let _ = fs::write(&world, format!("{id},{id},0\r\n"));
                    }
                    stream.write_all(&crate::rcon::packet(id, if login { 2 } else { 0 }, "ok")).unwrap();
                }));
            });
        }
    });
    (addr, heard)
}

/// A child process standing in for an empty server being stopped, with a console at `port`.
#[cfg(windows)]
pub(crate) fn empty_run(name: &str, port: u16) -> (PathBuf, Server, Arc<Engine>, ActiveRun, std::process::Child) {
    let root = std::env::temp_dir().join(format!("hub-{name}-{}", crate::config::new_id()));
    let server = Server {
        name: name.into(),
        endpoint: name.into(),
        folder: root.display().to_string(),
        map: "TheIsland_WP".into(),
        rcon_enabled: true,
        rcon_port: port,
        rcon_password: "pw".into(),
        ..Server::default()
    };
    fs::create_dir_all(server.saves_dir()).unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let child = process::hidden("cmd.exe")
        .args(["/D", "/C", "pause"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    fixture_run(&engine, &server, State::Stopping);
    let run = {
        let mut live = engine.live();
        live[0].players.clear();
        live[0].process = Process::open_or_watch(child.id());
        ActiveRun::capture(0, &server, &live[0])
    };
    (root, server, engine, run, child)
}

/// For a server that was killed: a busy PC can take a while to end it.
#[cfg(windows)]
fn ends(mut child: std::process::Child) -> bool {
    let asked = Instant::now();
    while child.try_wait().unwrap().is_none() && asked.elapsed() < Duration::from_secs(10) {
        thread::sleep(Duration::from_millis(10));
    }
    ended(child)
}

#[cfg(windows)]
fn ended(mut child: std::process::Child) -> bool {
    thread::sleep(Duration::from_millis(200));
    let ended = child.try_wait().unwrap().is_some();
    let _ = child.kill();
    let _ = child.wait();
    ended
}

#[cfg(windows)]
#[test]
fn one_missed_login_never_ends_a_server_without_a_save() {
    let (addr, heard) = slow_console(std::env::temp_dir().join(format!("eng202-{}", std::process::id())), 2);
    let (root, server, engine, run, child) = empty_run("eng202", addr.port());
    let _ = engine.save_and_exit(&run, &server, |entry| entry.state == State::Stopping);
    assert!(!ended(child), "it was up and only busy");
    let heard = lock(&heard).clone();
    let at = |command: &str| heard.iter().position(|h| h == command);
    assert!(at("SaveWorld").is_some() && at("SaveWorld") < at("DoExit"), "{heard:?}");
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn a_console_that_answered_a_moment_ago_keeps_the_server_up() {
    let (addr, _) = slow_console(PathBuf::new(), usize::MAX);
    let (root, server, engine, run, child) = empty_run("eng202-recent", addr.port());
    engine.live()[0].last_answer = Some(Instant::now());
    let kept = engine.save_and_exit(&run, &server, |entry| entry.state == State::Stopping);
    assert!(!ended(child), "{kept:?}");
    assert!(kept.is_err_and(|why| why.contains("a short while ago")));
    fs::remove_dir_all(root).unwrap();
    // One that hasn't answered at all is ended, as before, and that is said.
    let (root, server, engine, run, child) = empty_run("eng202-hung", addr.port());
    assert!(engine.save_and_exit(&run, &server, |entry| entry.state == State::Stopping).is_ok());
    assert!(ends(child));
    assert_eq!(bad_toasts(&engine), 1);
    fs::remove_dir_all(root).unwrap();
}

/// Two updates of one server asked for as the pipe's update route does, each run by the real queue: once the
/// second has started, the first's id still reports the first job, and the second's its own.
#[test]
fn each_tool_update_keeps_its_own_result_through_the_queue() {
    let id = crate::config::new_id();
    let root = std::env::temp_dir().join(&id);
    // Any file stands in for SteamCMD, as nothing here runs it.
    let steamcmd = std::env::current_exe().unwrap().to_string_lossy().into_owned();
    let servers = vec![
        Server {
            endpoint: id.clone(),
            folder: root.join("a").to_string_lossy().into_owned(),
            ..Server::default()
        },
        Server {
            endpoint: crate::config::new_id(),
            folder: root.join("b").to_string_lossy().into_owned(),
            ..Server::default()
        },
    ];
    let engine = Engine::new(
        crate::config::Config {
            servers,
            steamcmd_path: steamcmd,
            no_save: true,
            ..Default::default()
        },
        false,
    );
    let update = || {
        // The other server's update runs, so this one waits in the queue.
        engine.live()[1].state = State::Updating;
        let (update, (done, finished)) = (crate::config::new_id(), std::sync::mpsc::channel());
        assert_eq!(engine.update_as(0, Some(&id), false, Some(done)), Ok(Outcome::Queued));
        crate::web::track_update(&engine, &id, &update, Local::now(), finished);
        engine.live()[1].state = State::Stopped;
        update
    };
    // Its entry among the server's updates, once it has a result.
    let ours = |update: &str| {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let found = engine.live()[0]
                .updates
                .iter()
                .find(|(seen, _)| seen == update)
                .map(|(_, tracked)| *tracked);
            if found.is_some_and(|(_, result)| result.is_some()) || Instant::now() > deadline {
                return found;
            }
            std::thread::yield_now();
        }
    };
    let first = update();
    // Its turn comes, but the server was started meanwhile, so that job is refused.
    engine.live()[0].state = State::Running;
    engine.pump_queue();
    let refused = ours(&first);
    assert_eq!(refused.and_then(|(_, result)| result).map(|(_, ok)| ok), Some(false), "{refused:?}");
    engine.live()[0].state = State::Stopped;
    // A second, distinct one starts from the queue, and its job stops unexpectedly.
    lock(&TRIPS).push(id.clone());
    let second = update();
    // Without the gap the queue leaves between its jobs.
    *lock(&engine.next_queue_run) = None;
    engine.pump_queue();
    let ended = ours(&second);
    assert_eq!(ended.and_then(|(_, result)| result).map(|(_, ok)| ok), Some(false), "{ended:?}");
    assert!(
        engine.live()[0]
            .last_failure
            .as_ref()
            .is_some_and(|(_, text)| text.contains("stopped unexpectedly")),
        "the second job ran"
    );
    assert_eq!(ours(&first), refused, "the first id still reports the first job");
    let _ = fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn a_server_left_running_says_the_real_reason() {
    let (addr, heard) = slow_console(PathBuf::new(), 0);
    let (root, server, engine, mut run, child) = empty_run("eng214", addr.port());
    // Not one's own console as far as Windows says: another process listens there.
    run.binds.guessed = true;
    let why = engine
        .save_and_exit(&run, &server, |entry| entry.state == State::Stopping)
        .unwrap_err();
    assert!(
        why.contains("couldn't be verified") && !why.contains("players"),
        "nobody is on: {why}"
    );
    assert!(
        !ended(child) && lock(&heard).is_empty(),
        "nothing was sent to a console that may be another server's"
    );
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn a_planned_stop_left_undone_names_the_cause_and_reaches_the_bell_once() {
    let (root, server, engine, _, child) = empty_run("dif105", 1);
    engine.config().stop_countdown = false;
    let stop = |after| {
        {
            let mut live = engine.live();
            live[0].state = State::Running;
            live[0].run_binds = Some(launch::Effective {
                guessed: true,
                ..launch::effective(&server)
            });
        }
        let before = noted(&engine, "It was left running");
        assert!(engine.stop_if(0, 0, "", after, |_| true));
        // It reads as running a moment before the failure is told, and the note is the last thing told.
        assert!(
            within(Duration::from_secs(5), || noted(&engine, "It was left running") > before),
            "{:?}",
            engine.live()[0].log
        );
        assert_eq!(engine.state_of(0), Some(State::Running));
    };
    stop(After::UpdateRestart);
    stop(After::UpdateRestart);
    let bad: Vec<String> = lock(&engine.notices)
        .list()
        .iter()
        .filter(|n| n.text.contains("left running"))
        .map(|n| n.text.clone())
        .collect();
    assert!(bad.len() == 1 && bad[0].contains("Restart it from the app once"), "{bad:?}");
    assert_eq!(bad_toasts(&engine), 1, "once for the streak");
    assert!(!ended(child));
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn a_reconnected_server_is_saved_through_the_console_windows_says_is_its_own() {
    // This test's own process listens here, as a reconnected game does on its console.
    let world = std::env::temp_dir().join(format!("dif105-{}", std::process::id()));
    let (addr, heard) = slow_console(world, 0);
    let root = TestDir::new("hub-dif105");
    let server = Server {
        name: "found".into(),
        endpoint: "found".into(),
        folder: root.display().to_string(),
        map: "TheIsland_WP".into(),
        rcon_enabled: true,
        rcon_port: addr.port(),
        rcon_password: "stale".into(),
        ..Server::default()
    };
    fs::create_dir_all(server.saves_dir()).unwrap();
    fs::create_dir_all(server.ini_dir()).unwrap();
    fs::write(
        server.ini_dir().join("GameUserSettings.ini"),
        format!("[ServerSettings]\r\nRCONPort={}\r\nServerAdminPassword=pw\r\n", addr.port()),
    )
    .unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let mut run = fixture_run(&engine, &server, State::Stopping);
    run.binds.guessed = true;
    run.password = None;
    // Where a guessed run saves isn't known, so no file tells when the save is done.
    run.world = None;
    let began = Instant::now();
    assert_eq!(engine.save_and_exit(&run, &server, |entry| entry.state == State::Stopping), Ok(()));
    assert!(
        began.elapsed() >= waits().save_new_world_wait,
        "told to exit {:?} after the save was asked for",
        began.elapsed()
    );
    let heard = lock(&heard).clone();
    assert!(
        heard.iter().any(|h| h == "SaveWorld") && heard.iter().any(|h| h == "DoExit"),
        "{heard:?}"
    );
    engine.live()[0].process = None;
}

#[cfg(windows)]
#[test]
fn an_unverified_server_whose_console_turns_the_password_down_is_never_ended() {
    // `guessed`: no readable command line. Not: two copies run from its install, so its settings file proves no
    // password, and with no log of its own nobody is known to be on.
    for guessed in [true, false] {
        let (addr, heard) = slow_console(PathBuf::new(), 0);
        let (root, server, engine, mut run, child) = empty_run("dif105-wrong", addr.port());
        fs::create_dir_all(server.ini_dir()).unwrap();
        fs::write(
            server.ini_dir().join("GameUserSettings.ini"),
            format!(
                "[ServerSettings]\r\nRCONPort={}\r\nServerAdminPassword=changed since\r\n",
                addr.port()
            ),
        )
        .unwrap();
        run.binds.guessed = guessed;
        run.password = None;
        run.world = None;
        LISTENS.set(Some((child.id(), addr)));
        let kept = engine.save_and_exit(&run, &server, |entry| entry.state == State::Stopping);
        LISTENS.set(None);
        assert!(lock(&heard).iter().any(|h| h == "changed since"), "its console was asked");
        assert!(!ended(child), "its players aren't known, and nothing was saved: {kept:?}");
        assert!(kept.is_err_and(|why| why.contains("couldn't be verified")));
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(windows)]
#[test]
fn a_planned_stop_left_undone_is_reported_again_the_next_day() {
    let (root, server, engine, _, child) = empty_run("dif105-daily", 1);
    engine.config().stop_countdown = false;
    let stop = || {
        {
            let mut live = engine.live();
            live[0].state = State::Running;
            live[0].run_binds = Some(launch::Effective {
                guessed: true,
                ..launch::effective(&server)
            });
        }
        let before = noted(&engine, "It was left running");
        assert!(engine.stop_if(0, 0, "", After::UpdateRestart, |_| true));
        // It reads as running a moment before the failure is told, and the note is the last thing told.
        assert!(within(Duration::from_secs(5), || noted(&engine, "It was left running") > before));
        assert_eq!(engine.state_of(0), Some(State::Running));
    };
    stop();
    lock(&engine.toasts).clear();
    stop();
    assert_eq!(bad_toasts(&engine), 0);
    engine.live()[0].left_told = Some(Local::now() - chrono::TimeDelta::hours(24));
    stop();
    assert!(
        within(Duration::from_secs(5), || bad_toasts(&engine) == 1),
        "a server that is never restarted must not be forgotten"
    );
    lock(&engine.toasts).clear();
    engine.live()[0].left_told = Some(Local::now() + chrono::TimeDelta::days(30));
    stop();
    assert!(
        within(Duration::from_secs(5), || bad_toasts(&engine) == 1),
        "told by a clock that was ahead then"
    );
    assert!(!ended(child));
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn only_a_listener_the_connection_reaches_proves_a_console() {
    let pid = std::process::id();
    let one = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let held = std::net::TcpListener::bind(one).unwrap();
    assert!(process::listens_on(pid, one));
    assert!(!process::listens_on(pid + 1, one));
    assert!(
        !process::listens_on(pid, SocketAddr::new("127.0.0.2".parse().unwrap(), one.port())),
        "it listens on another address"
    );
    drop(held);
    let every = std::net::TcpListener::bind("0.0.0.0:0").unwrap().local_addr().unwrap().port();
    let held = std::net::TcpListener::bind(("0.0.0.0", every)).unwrap();
    assert!(process::listens_on(pid, SocketAddr::new("127.0.0.1".parse().unwrap(), every)));
    drop(held);
    let held = std::net::TcpListener::bind("[::]:0").unwrap();
    assert!(process::listens_on(
        pid,
        SocketAddr::new("127.0.0.1".parse().unwrap(), held.local_addr().unwrap().port())
    ));
}

#[cfg(windows)]
#[test]
fn the_connection_kept_open_is_tried_before_a_stop_gives_up() {
    let world = std::env::temp_dir().join(format!("eng202-kept-{}", std::process::id()));
    // It takes one connection, the one kept since the polls, and lets every later login hang up.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let heard = Arc::new(Mutex::new(Vec::new()));
    let log = heard.clone();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        thread::spawn(move || listener.incoming().for_each(drop));
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| loop {
            let (id, body) = read_test_rcon(&mut stream);
            lock(&log).push(body.clone());
            if body == "SaveWorld" {
                fs::write(&world, b"saved").unwrap();
            }
            stream
                .write_all(&crate::rcon::packet(id, if body == "pw" { 2 } else { 0 }, "ok"))
                .unwrap();
        }));
    });
    let (root, server, engine, run, child) = empty_run("eng202-kept", addr.port());
    let mut kept = Rcon::connect(addr, "pw").unwrap();
    kept.command("ListPlayers").unwrap();
    lock(&engine.rcon_links).insert((addr, "pw".into()), Arc::new(Mutex::new(kept)));
    engine.live()[0].last_answer = Some(Instant::now());
    // It exits once told to.
    let watch = (heard.clone(), engine.clone());
    thread::spawn(move || {
        if within(Duration::from_secs(60), || lock(&watch.0).iter().any(|h| h == "SaveWorld")) {
            thread::sleep(Duration::from_secs(3));
            watch.1.live()[0].state = State::Stopped;
        }
    });
    let saved = engine.save_and_exit(&run, &server, |entry| entry.state == State::Stopping);
    assert!(lock(&heard).iter().any(|h| h == "SaveWorld"), "{saved:?}");
    assert!(!ended(child));
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn update_alls_turn_leaves_nothing_behind_for_a_server_another_stop_brings_back() {
    let root = TestDir::new("hub-eng205-stops");
    for after in [
        After::Scheduled,
        After::Timed,
        After::Memory,
        After::Nothing,
        After::Restart,
        After::UpdateRestart,
        After::QueueRestart,
        After::QueueUpdateRestart,
    ] {
        let server = Server {
            name: "a".into(),
            endpoint: "a".into(),
            folder: root.display().to_string(),
            rcon_enabled: false,
            ..Server::default()
        };
        let engine = Engine::new(
            Config {
                servers: vec![server],
                restart_countdown: 5,
                stop_countdown: true,
                skip_countdown_if_empty: false,
                no_save: true,
                ..Config::default()
            },
            false,
        );
        // This test's own process stands in for the game; the countdown is called off long before its end.
        engine.live()[0].state = State::Running;
        engine.live()[0].process = Process::open(std::process::id());
        lock(&engine.pending_restarts).push(0);
        assert!(engine.stop_if(0, 5, "", after, |_| true));
        assert!(within(Duration::from_secs(5), || engine.counting_down(0)));
        assert!(engine.begin_turn(&[(0, "a".into(), TurnPlan::Update(5))]).is_empty());
        let group = matches!(after, After::QueueRestart | After::QueueUpdateRestart);
        let left = lock(&engine.pending_restarts).clone();
        engine.cancel_countdown(0);
        assert!(within(Duration::from_secs(5), || engine.state_of(0) == Some(State::Running)));
        engine.live()[0].process = None;
        assert_eq!(
            left.len(),
            usize::from(group),
            "its keep running, mod checks and removal would wait for it for good"
        );
    }
}

#[test]
fn a_group_restart_whose_game_is_gone_is_still_queued() {
    for after in [After::QueueRestart, After::QueueUpdateRestart] {
        let server = Server {
            endpoint: "a".into(),
            ..Server::default()
        };
        let engine = Engine::new(
            Config {
                servers: vec![server.clone()],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        // Its game has gone, and the 5 s or more before its restart is queued aren't over.
        engine.live()[0].stop_after = Some(after);
        lock(&engine.pending_restarts).push(0);
        assert!(engine.begin_turn(&[(0, "a".into(), TurnPlan::Update(5))]).is_empty());
        lock(&engine.update_line).waiting.push_back((0, "a".into(), TurnPlan::Update(5)));
        engine.give_up_update_line();
        engine.after_stop(0, &server, after, Local::now().date_naive(), None);
        assert!(
            matches!(lock(&engine.queue).front(), Some(Queued::Restart(0) | Queued::UpdateStart(0, _))),
            "nothing else would start it"
        );
        assert!(lock(&engine.pending_restarts).is_empty());
        assert!(engine.live()[0].stop_after.is_none(), "that stop is over");
    }
    // A force stop calls it all off.
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                endpoint: "a".into(),
                ..Server::default()
            }],
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.live()[0].stop_after = Some(After::QueueRestart);
    engine.kill_by_user(0);
    assert!(engine.live()[0].stop_after.is_none());
}

#[cfg(windows)]
#[test]
fn a_save_that_was_sent_is_never_sent_again() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let saves = Arc::new(Mutex::new(0));
    let count = saves.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let (Ok(mut stream), count) = (stream, count.clone()) else {
                continue;
            };
            thread::spawn(move || {
                let (id, _) = read_test_rcon(&mut stream);
                stream.write_all(&crate::rcon::packet(id, 2, "")).unwrap();
                // It takes the command and drops the link without an answer.
                read_test_rcon(&mut stream);
                *lock(&count) += 1;
            });
        }
    });
    let (root, _, engine, run, child) = empty_run("dif105-sent", addr.port());
    for command in ["SaveWorld", "DoExit"] {
        *lock(&saves) = 0;
        assert!(matches!(
            engine.command_soon(&run, command, &|entry: &Live| entry.state == State::Stopping),
            Err((true, _))
        ));
        thread::sleep(Duration::from_millis(200));
        assert_eq!(*lock(&saves), 1, "each {command} would queue behind the last");
    }
    assert!(!ended(child));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_download_failing_all_day_names_the_remedy() {
    let (root, _, _, server, _) = update_fixture("eng208-remedy");
    let servers = vec![Server {
        endpoint: "a".into(),
        name: "a".into(),
        ..server
    }];
    let engine = Engine::new(
        Config {
            servers: servers.clone(),
            servers_folder: root.join("all").to_string_lossy().into_owned(),
            shared_cache: true,
            update_retries: 1,
            steamcmd_path: root.join("missing.exe").to_string_lossy().into_owned(),
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let cache = engine.config().update_cache();
    let told = || {
        lock(&engine.notices)
            .list()
            .iter()
            .filter(|n| n.text.contains("delete the shared download"))
            .count()
    };
    for _ in 0..2 {
        assert!(!engine.fetch_ahead(0, &cache, Some("9")));
    }
    assert_eq!((bad_toasts(&engine), told()), (1, 0), "Steam may only have been away");
    for _ in 0..2 {
        assert!(!engine.fetch_ahead(0, &cache, Some("9")));
    }
    assert_eq!(
        (bad_toasts(&engine), told()),
        (2, 1),
        "nothing else ever throws a damaged one away, and it is said once"
    );
    // An update that needs it says so too.
    engine.update_blocking(0, &servers[0], false);
    assert_eq!(told(), 2);
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn the_remedy_follows_steams_own_full_stop_without_another() {
    let (root, _, _, server, _) = update_fixture("eng208-stop");
    let server = Server {
        endpoint: "a".into(),
        name: "a".into(),
        ..server
    };
    let steamcmd = root.join("tools").join("steamcmd.bat");
    fs::create_dir_all(steamcmd.parent().unwrap()).unwrap();
    fs::write(
        &steamcmd,
        "@echo off\r\necho Error! App '2430930' state is 0x6 after update job.\r\nexit /b 1\r\n",
    )
    .unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![server.clone()],
            servers_folder: root.join("all").to_string_lossy().into_owned(),
            shared_cache: true,
            update_retries: 1,
            steamcmd_path: steamcmd.to_string_lossy().into_owned(),
            no_save: true,
            ..Config::default()
        },
        false,
    );
    let cache = engine.config().update_cache();
    for _ in 0..3 {
        assert!(!engine.fetch_ahead(0, &cache, Some("9")));
    }
    let said = || lock(&engine.notices).list().iter().map(|n| n.text.clone()).collect::<Vec<String>>();
    assert!(
        said()
            .iter()
            .any(|text| text.contains("after update job. It has failed several times today")),
        "{:?}",
        said()
    );
    // Without the remedy Steam's sentence stays as it is, and an update that needs the download says the same.
    assert!(said().iter().any(|text| text.ends_with("after update job.")), "{:?}", said());
    engine.update_blocking(0, &server, false);
    assert!(
        said()
            .iter()
            .any(|text| text.contains("failed: ") && text.contains("after update job. It has failed")),
        "{:?}",
        said()
    );
    assert!(!said().iter().any(|text| text.contains("..")), "{:?}", said());
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn a_group_restart_lists_a_server_as_its_stop_begins() {
    let engine = Engine::new(
        Config {
            servers: vec![
                Server {
                    endpoint: "a".into(),
                    rcon_enabled: false,
                    ..Server::default()
                },
                Server {
                    endpoint: "b".into(),
                    ..Server::default()
                },
            ],
            skip_countdown_if_empty: false,
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.live()[0].state = State::Running;
    engine.live()[0].process = Process::open(std::process::id());
    engine.stop_all(None, 5, "", After::UpdateRestart);
    assert_eq!(*lock(&engine.pending_restarts), [0], "not the stopped one");
    engine.give_up_update_line();
    assert_eq!(*lock(&engine.pending_restarts), [0], "or nothing would start it again");
    assert!(within(Duration::from_secs(5), || engine.counting_down(0)));
    engine.cancel_countdown(0);
    assert!(within(Duration::from_secs(5), || engine.state_of(0) == Some(State::Running)));
    engine.live()[0].process = None;
}

#[test]
fn a_failed_download_calls_off_a_restart_all_with_update_taken_one_at_a_time() {
    let (root, server, _) = direct_update("eng205-bulk", NO_LOGIN);
    let servers: Vec<Server> = ["a", "b", "c"]
        .map(|id| Server {
            name: id.into(),
            endpoint: id.into(),
            folder: if id == "a" {
                server.folder.clone()
            } else {
                root.join(id).display().to_string()
            },
            ..server.clone()
        })
        .to_vec();
    let steamcmd = root.join("tools").join("steamcmd.bat").display().to_string();
    let engine = Engine::new(
        Config {
            servers: servers.clone(),
            steamcmd_path: steamcmd,
            update_retries: 1,
            shared_cache: false,
            one_restart_at_a_time: true,
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.live()[1].state = State::Running;
    engine.live()[2].state = State::Running;
    engine.restart_group(vec![1], true);
    engine.restart_group(vec![2], false);
    assert!(engine.waiting_for(1).is_some() && engine.waiting_for(2).is_some());
    engine.update_blocking(0, &servers[0], false);
    assert_eq!(
        engine.waiting_for(1),
        None,
        "its players would be sent off for an update that can't come"
    );
    assert!(engine.live()[1].log.iter().any(|line| line.contains("called off")));
    assert!(engine.waiting_for(2).is_some(), "a plain restart still comes");
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn a_save_whose_run_ended_first_still_gets_its_result() {
    let (addr, _) = slow_console(std::env::temp_dir().join(format!("pri303-run-{}", std::process::id())), 0);
    let (root, _, engine, run, child) = empty_run("pri303-run", addr.port());
    engine.live()[0].state = State::Running;
    let result = engine.request_world_save(run).unwrap();
    // It stopped and started again before the world was seen on disk.
    engine.live()[0].run_generation += 1;
    assert!(result.recv_timeout(Duration::from_secs(10)).unwrap().is_err());
    let saved = engine.live()[0].last_world_save;
    assert!(
        saved.is_some_and(|(_, result)| result.is_some_and(|(_, ok)| !ok)),
        "it would show as being written for good: {saved:?}"
    );
    assert!(!ended(child));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_connection_lost_while_downloading_never_throws_the_cache_away() {
    let root = TestDir::new("hub-eng208-lost");
    let folder = root.join("UpdateCache");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("game.dll"), "15 GB").unwrap();
    let steamcmd = root.join("steamcmd.bat");
    fs::write(&steamcmd, "@echo off\r\necho  Update state (0x5) verifying install, progress: 99.17 (5000 / 12000)\r\necho  Update state (0x61) downloading, progress: 42.17 (5000 / 12000)\r\necho Error! App '2430930' state is 0x402 after update job.\r\nexit /b 1\r\n").unwrap();
    let engine = Engine::new(
        Config {
            servers: vec![Server {
                endpoint: "a".into(),
                ..Server::default()
            }],
            update_retries: 1,
            steamcmd_path: steamcmd.to_string_lossy().into_owned(),
            no_save: true,
            ..Config::default()
        },
        false,
    );
    engine.config().servers_folder = root.display().to_string();
    for _ in 0..2 {
        assert!(!engine.fetch_ahead(0, &folder, Some("1")));
    }
    assert!(folder.join("game.dll").is_file(), "Steam carries on from there next time");
}

#[test]
fn plugin_backups_are_never_pruned_with_the_imports() {
    let root = TestDir::new("hub-eng218-prune");
    let (file, backups) = (root.join("config.json"), root.join("backups"));
    fs::create_dir_all(&root).unwrap();
    fs::write(&file, "shop").unwrap();
    let other = root.join("other.txt");
    fs::write(&other, "other").unwrap();
    let kept = backup::create_plugins(&root, std::slice::from_ref(&file), &backups).unwrap();
    for _ in 0..4 {
        backup::create_import(&root, std::slice::from_ref(&other), &backups, 1).unwrap();
    }
    // Looked into, as a later import may take the name of one pruned.
    let holds = |path: &Path| {
        fs::File::open(path)
            .ok()
            .and_then(|file| zip::ZipArchive::new(file).ok())
            .is_some_and(|zip| zip.index_for_name("config.json").is_some())
    };
    assert!(holds(&kept), "the only copy of the plugins' data");
    let moved = root.join("moved");
    backup::move_all(&backups, &moved).unwrap();
    assert!(
        holds(&moved.join(backup::IMPORT_FOLDER).join(kept.file_name().unwrap())),
        "it goes along when the backups move"
    );
}

#[cfg(windows)]
#[test]
fn wild_dinos_cleared_by_any_command_are_noted_as_they_make_the_world_smaller() {
    let (addr, _) = slow_console(PathBuf::new(), 0);
    let (root, _, engine, _, child) = empty_run("dinos-noted", addr.port());
    engine.live()[0].state = State::Running;
    let run = engine.active_run(0, "dinos-noted").unwrap();
    engine.rcon_on(&run, "ListPlayers").unwrap();
    assert!(engine.config().dinos_cleared.is_empty() && engine.live()[0].dinos_cleared.is_none());
    let server = engine.server(0).unwrap();
    let sent: [&dyn Fn(&str) -> bool; 3] = [
        &|command| engine.rcon_on(&run, command).is_ok(),
        &|command| engine.rcon_kept(&run, command).is_ok(),
        &|command| engine.rcon_checked(&server, command).is_ok(),
    ];
    for (way, send) in sent.iter().enumerate() {
        engine.config().dinos_cleared.clear();
        engine.live()[0].dinos_cleared = None;
        assert!(send("cheat destroywilddinos"), "{way}");
        let noted = engine.config().dinos_cleared.contains_key("dinos-noted");
        assert!(noted && engine.live()[0].dinos_cleared.is_some(), "{way}");
    }
    assert!(!ended(child));
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn a_server_counting_down_still_takes_commands() {
    let (addr, _) = slow_console(PathBuf::new(), 0);
    let (root, _, engine, _, child) = empty_run("eng215", addr.port());
    engine.live()[0].in_countdown = true;
    let run = engine.active_run(0, "eng215").unwrap_or_else(|why| panic!("it is fully up: {why}"));
    assert!(engine.rcon_on(&run, "ListPlayers").is_ok());
    assert_eq!(engine.running_as(0, "eng215"), Ok(()), "nor does Discord call it stopped");
    engine.live()[0].in_countdown = false;
    assert!(
        engine.active_run(0, "eng215").is_err_and(|why| why.contains("shutting down")),
        "it saves and exits now"
    );
    assert!(!ended(child));
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn remote_commands_share_one_login() {
    let (addr, heard) = slow_console(PathBuf::new(), 0);
    let (root, _, engine, run, child) = empty_run("dif307", addr.port());
    engine.live()[0].state = State::Running;
    for _ in 0..3 {
        assert!(engine.rcon_kept(&run, "ListPlayers").is_ok());
    }
    assert_eq!(
        lock(&heard).iter().filter(|h| *h == "(login)").count(),
        1,
        "each login costs the game a connection and a tick"
    );
    // Never another run's connection.
    engine.live()[0].run_generation += 1;
    assert!(engine.rcon_kept(&run, "ListPlayers").is_err());
    assert_eq!(lock(&heard).iter().filter(|h| *h == "ListPlayers").count(), 3);
    assert!(!ended(child));
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn a_ban_on_every_server_reaches_the_running_ones_and_names_those_it_did_not() {
    let id = "0123456789abcdef0123456789abcdef";
    let (root, engine) = with_worlds("ux17", &["stopped", "told", "silent", "busy"]);
    let list = |i: usize| engine.server(i).unwrap().ban_list();
    let (addr, heard) = slow_console(list(1), 0);
    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    for (i, port) in [(1, addr.port()), (2, dead)] {
        let server = {
            let mut config = engine.config();
            (
                config.servers[i].rcon_enabled,
                config.servers[i].rcon_port,
                config.servers[i].rcon_password,
            ) = (true, port, "pw".into());
            config.servers[i].clone()
        };
        let mut live = engine.live();
        live[i].state = State::Running;
        live[i].process = Process::open_or_watch(std::process::id());
        live[i].run_binds = Some(launch::effective(&server));
        live[i].run_password = Some("pw".into());
    }
    engine.live()[3].state = State::Updating;
    engine.set_banned_on_all(None, id, "Griefer", true);
    assert!(
        within(Duration::from_secs(40), || lock(&engine.notices)
            .list()
            .iter()
            .any(|n| n.text.contains("Griefer"))),
        "a server left out is never skipped in silence"
    );
    let text = lock(&engine.notices)
        .list()
        .iter()
        .find(|n| n.text.contains("Griefer"))
        .unwrap()
        .text
        .clone();
    assert!(
        text.contains("banned on 2 of 4 servers")
            && text.contains("silent: ")
            && text.contains("busy: ")
            && !text.contains("told: ")
            && !text.contains("stopped: "),
        "{text}"
    );
    assert!(
        lock(&heard).contains(&format!("BanPlayer {id}")),
        "nobody is online there, and it is told all the same"
    );
    assert!(banlist::read(&list(0)).unwrap().contains(&id.to_string()));
    assert!(
        banlist::read(&list(2)).unwrap().contains(&id.to_string()),
        "it holds from its next start"
    );
    assert!(!list(3).exists(), "an update is at its files");
    for entry in engine.live().iter_mut() {
        entry.process = None;
    }
    // One cluster only.
    for entry in engine.live().iter_mut() {
        entry.state = State::Stopped;
    }
    engine.config().servers[0].cluster_id = "east".into();
    engine.set_banned_on_all(Some("east"), id, "Griefer", false);
    assert!(within(Duration::from_secs(5), || lock(&engine.toasts)
        .iter()
        .any(|t| t.contains("unbanned on 1 server"))));
    assert!(!banlist::read(&list(0)).unwrap().contains(&id.to_string()) && banlist::read(&list(1)).unwrap().contains(&id.to_string()));
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn an_unreadable_ban_list_never_stops_the_ban_of_a_player_who_is_on() {
    let id = "0123456789abcdef0123456789abcdef";
    let (root, engine) = with_worlds("pri210", &["a"]);
    let mut server = engine.server(0).unwrap();
    let path = server.ban_list();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, b"// Griefer Jos\xe9\r\n").unwrap();
    let (addr, heard) = slow_console(path, 0);
    (server.rcon_enabled, server.rcon_port, server.rcon_password) = (true, addr.port(), "pw".into());
    engine.config().servers[0] = server.clone();
    fixture_run(&engine, &server, State::Running);
    engine.live()[0].players.push(Player {
        name: "Griefer".into(),
        id: id.into(),
        profile: String::new(),
    });
    assert_eq!(engine.change_ban(0, id, true), Ok(true), "the game writes its own list");
    assert!(lock(&heard).contains(&format!("BanPlayer {id}")));
    engine.live()[0].process = None;
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_backup_of_a_server_starting_or_stopping_says_what_to_wait_for() {
    // The buttons are drawn and pressed in `ui::backups`.
    let (root, engine) = with_worlds("dif107", &["a"]);
    for (state, words) in [(State::Starting, "has started"), (State::Stopping, "has stopped")] {
        engine.set_state(0, state);
        assert!(
            engine.backup_as(0, None, BackupKind::Manual).is_err_and(|why| why.contains(words)),
            "no other backup is running"
        );
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn removing_the_server_api_backs_up_what_the_plugins_keep() {
    let (root, engine) = with_worlds("eng218", &["a"]);
    engine.config().no_save = false;
    let server = engine.server(0).unwrap();
    let plugin = server.win64().join("ArkApi").join("Plugins").join("ArkShop");
    fs::create_dir_all(&plugin).unwrap();
    for file in ["config.json", "ArkShop.db", "ArkShop.dll"] {
        fs::write(plugin.join(file), file).unwrap();
    }
    // No place to back it up to: nothing is removed.
    fs::write(root.join("backups"), "a file").unwrap();
    let removed = std::cell::Cell::new(0);
    let remove = |_: &Path| {
        removed.set(removed.get() + 1);
        Ok(())
    };
    assert!(engine
        .remove_api_on_install(0, &server, |_| None, remove)
        .is_err_and(|why| why.contains("nothing was removed")));
    assert_eq!(removed.get(), 0);
    fs::remove_file(root.join("backups")).unwrap();
    let mut nested = server.clone();
    nested.backup_dir = plugin.join("backups").to_string_lossy().into_owned();
    assert!(engine
        .remove_api_on_install(0, &nested, |_| None, remove)
        .is_err_and(|why| why.contains("outside ArkApi")));
    assert_eq!(removed.get(), 0);
    assert!(!plugin.join("backups").exists());
    assert_eq!(engine.remove_api_on_install(0, &server, |_| None, remove), Ok(1));
    assert_eq!(removed.get(), 1);
    let zip = fs::read_dir(server.backups_dir().join(backup::IMPORT_FOLDER))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let archive = zip::ZipArchive::new(fs::File::open(&zip).unwrap()).unwrap();
    let names: Vec<_> = archive.file_names().collect::<Result<_, _>>().unwrap();
    assert!(
        names.iter().any(|n| n.ends_with("ArkShop/config.json")) && names.iter().any(|n| n.ends_with("ArkShop.db")) && names.len() == 2,
        "{names:?}"
    );
    assert!(
        engine.live()[0].log.iter().any(|line| line.contains(&zip.display().to_string())),
        "and where it is"
    );
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn manual_and_api_countdowns_do_not_skip_a_missing_or_stale_roster() {
    let (root, server, engine, run, child) = empty_run("stale-roster", 1);
    {
        let mut config = engine.config();
        config.skip_countdown_if_empty = true;
        config.countdown_chat = false;
        config.countdown_broadcast = false;
    }
    for after in [After::Nothing, After::ApiUpdateRestart] {
        for roster in [None, Some(Instant::now() - Duration::from_secs(90))] {
            engine.live()[0].roster_at = roster;
            // Cancel once the initial warning has been recorded, without waiting out the countdown.
            let waiting = |live: &Live| !live.log.iter().any(|line| line.contains("countdown started"));
            assert!(!engine.countdown(&run, &server, (Some(1), None), "", after, waiting));
            assert_eq!(noted(&engine, "countdown started"), 1);
            engine.live()[0].clear_log();
        }
        engine.live()[0].roster_at = Some(Instant::now());
        assert!(engine.countdown(&run, &server, (Some(1), None), "", after, |_| true));
        assert_eq!(noted(&engine, "countdown started"), 0);
    }
    assert!(!ended(child));
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn players_hear_of_an_update_only_when_the_stop_brings_one() {
    let (root, server, engine, run, child) = empty_run("stock-reason", 1);
    {
        let mut config = engine.config();
        config.skip_messages_if_empty = true;
        config.skip_countdown_if_empty = false;
        config.countdown_chat = false;
        config.countdown_broadcast = false;
    }
    // Nobody is on, so the warning goes to the console, and the first one is enough.
    let waiting = |live: &Live| !live.log.iter().any(|line| line.contains("will stop in"));
    let said = |reason: &str, after: After| {
        engine.live()[0].clear_log();
        engine.live()[0].roster_at = Some(Instant::now());
        assert!(!engine.countdown(&run, &server, (Some(1), None), reason, after, waiting));
        let live = engine.live();
        live[0].log.iter().find(|line| line.contains("will stop in")).cloned().unwrap()
    };
    for (reason, after, told) in [
        ("", After::Restart, false),
        ("", After::Nothing, false),
        ("", After::UpdateRestart, true),
        ("", After::Update, true),
        (" ", After::UpdateRestart, false),
    ] {
        let line = said(reason, after);
        assert_eq!(line.contains(DEFAULT_REASON), told, "{line}");
    }
    engine.config().shutdown_reason = "for a wipe".into();
    assert!(said("", After::Restart).contains("for a wipe"));
    // The dialog's own box was emptied.
    assert!(!said(" ", After::Restart).contains("for a wipe"));
    assert!(!ended(child));
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn an_empty_server_gets_no_countdown_warning() {
    let (root, server, engine, run, child) = empty_run("eng227", 1);
    engine.config().skip_countdown_if_empty = true;
    // A missing roster must preserve the warning even when no players are listed.
    engine.live()[0].roster_at = Some(Instant::now());
    assert!(engine.countdown(&run, &server, (Some(10), None), "", After::Restart, |_| true));
    assert_eq!(noted(&engine, "countdown started"), 0, "{:?}", engine.live()[0].log);
    assert!(!ended(child));
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn a_copy_that_ends_part_way_holds_every_start_until_it_is_repaired() {
    let (root, engine) = with_worlds("eng210", &["source", "target"]);
    engine.use_test_settings_target(&root.join("config.json"));
    engine.config().no_save = false;
    let (source, target) = (engine.server(0).unwrap(), engine.server(1).unwrap());
    fs::create_dir_all(Path::new(&source.folder).join("Engine")).unwrap();
    fs::write(Path::new(&source.folder).join("Engine").join("game.dll"), "new").unwrap();
    fs::write(Path::new(&source.folder).join("Engine").join("blocked"), "new").unwrap();
    fs::create_dir_all(Path::new(&target.folder).join("Engine").join("blocked")).unwrap();
    engine
        .import_files(&engine.server(1).unwrap().endpoint, PathBuf::from(&source.folder), true)
        .unwrap();
    wait_stopped(&engine, 1);
    assert!(Path::new(&target.folder).join("Engine").join("game.dll").exists());
    assert!(steam::needs_repair(Path::new(&target.folder)), "it may hold two builds");
    assert!(engine.start(1, None).unwrap_err().contains("partly"));
    // A whole copy ends that.
    fs::remove_dir_all(Path::new(&target.folder).join("Engine").join("blocked")).unwrap();
    engine
        .import_files(&engine.server(1).unwrap().endpoint, PathBuf::from(&source.folder), true)
        .unwrap();
    wait_stopped(&engine, 1);
    assert!(!steam::needs_repair(Path::new(&target.folder)));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_copy_needs_both_folders_to_itself() {
    let (root, engine) = with_worlds("eng210-claim", &["source", "target"]);
    let (source, target) = (engine.server(0).unwrap(), engine.server(1).unwrap());
    fs::create_dir_all(Path::new(&source.folder).join("Engine")).unwrap();
    fs::write(Path::new(&source.folder).join("Engine").join("game.dll"), "new").unwrap();
    for folder in [&source.folder, &target.folder] {
        let _other = FileClaim::backup(&[Path::new(folder)]).unwrap();
        engine
            .import_files(&engine.server(1).unwrap().endpoint, PathBuf::from(&source.folder), true)
            .unwrap();
        wait_stopped(&engine, 1);
        assert!(
            !Path::new(&target.folder).join("Engine").join("game.dll").exists(),
            "another task uses {folder}"
        );
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn file_import_refuses_unpersistable_changes_and_shared_pending_edits() {
    let (root, engine) = with_worlds("import-edits", &["source", "target"]);
    engine.use_test_settings_target(&root.join("config.json"));
    let source = engine.server(0).unwrap();
    let target = engine.server(1).unwrap();
    let marker = Path::new(&target.folder).join("copied");
    fs::write(Path::new(&source.folder).join("copied"), b"test").unwrap();
    let run = || {
        let (send, report) = mpsc::channel();
        engine
            .import_files_reported(&target.endpoint, PathBuf::from(&source.folder), true, None, Some(send))
            .unwrap()
            .join()
            .unwrap();
        report.recv().unwrap()
    };
    assert!(!run());
    assert!(!marker.exists());
    engine.config().no_save = false;
    engine.fail_saves.store(true, Ordering::SeqCst);
    assert!(!run());
    assert!(!marker.exists());
    engine.fail_saves.store(false, Ordering::SeqCst);
    let sibling = engine.add_server(Server {
        name: "Other".into(),
        folder: target.folder.clone(),
        ..Server::default()
    });
    engine.config().servers[sibling]
        .pending_files
        .push(["Game.ini".into(), "old".into()]);
    assert!(!run());
    assert!(!marker.exists());
    assert_eq!(engine.config().servers[sibling].pending_files.len(), 1);
    engine.config().servers[sibling].pending_files.clear();
    engine.config().servers[1]
        .pending_ini
        .push(["Game.ini".into(), "section".into(), "key".into(), "old".into()]);
    assert!(!run());
    assert!(!marker.exists());
    assert_eq!(engine.config().servers[1].pending_ini.len(), 1);
    engine.config().servers[1].pending_ini.clear();
    assert!(run());
    assert!(marker.exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn user_settings_publication_failure_leaves_import_held_and_no_foreign_address() {
    let (root, engine) = with_worlds("import-admin-blocked", &["source", "target"]);
    engine.use_test_settings_target(&root.join("config.json"));
    engine.config().no_save = false;
    let (source, target) = (engine.server(0).unwrap(), engine.server(1).unwrap());
    let settings = target.ini_dir().join("GameUserSettings.ini");
    fs::create_dir_all(&settings).unwrap();
    fs::create_dir_all(source.ini_dir()).unwrap();
    fs::write(
        source.ini_dir().join("GameUserSettings.ini"),
        "[ServerSettings]\nAdminListURL=http://127.0.0.1:8765/adminlist/source.txt\n",
    )
    .unwrap();
    let (send, report) = mpsc::channel();
    engine
        .import_files_reported(&target.endpoint, source.folder.into(), true, None, Some(send))
        .unwrap()
        .join()
        .unwrap();
    assert!(!report.recv().unwrap());
    assert!(steam::needs_repair(Path::new(&target.folder)));
    assert!(settings.is_dir());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn copied_files_never_bring_another_servers_admin_list() {
    let (root, engine) = with_worlds("pri502", &["source", "target"]);
    engine.use_test_settings_target(&root.join("config.json"));
    engine.config().no_save = false;
    let (source, target) = (engine.server(0).unwrap(), engine.server(1).unwrap());
    for server in [&source, &target] {
        fs::create_dir_all(server.ini_dir()).unwrap();
    }
    let file = |server: &Server| server.ini_dir().join("GameUserSettings.ini");
    fs::write(
        file(&source),
        "[ServerSettings]\r\nXPMultiplier=2\r\nAdminListURL=\"http://127.0.0.1:8765/adminlist/source.txt\"\r\n",
    )
    .unwrap();
    engine
        .import_files(&engine.server(1).unwrap().endpoint, PathBuf::from(&source.folder), true)
        .unwrap();
    wait_stopped(&engine, 1);
    let copied = fs::read_to_string(file(&target)).unwrap();
    assert!(
        copied.contains("XPMultiplier=2") && !copied.contains("AdminListURL"),
        "the source's admins would be admins here: {copied}"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_shared_downloads_page_looks_the_folders_up_only_when_something_changed() {
    let (root, engine) = with_worlds("eng219", &["a"]);
    engine.config().shared_cache = true;
    engine.config().servers_folder = root.join("all").display().to_string();
    engine.read_cache_status();
    let first = lock(&engine.cache_overlap).as_ref().map(|(at, ..)| *at);
    engine.read_cache_status();
    assert!(first.is_some() && lock(&engine.cache_overlap).as_ref().map(|(at, ..)| *at) == first);
    // A server moved into the download is seen at once.
    let cache = engine.config().update_cache();
    engine.config().servers[0].folder = cache.join("server").display().to_string();
    assert!(engine.read_cache_status().contains("Not in use"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_folder_written_with_dot_dot_is_refused_on_linux_and_kept_apart_from_others() {
    let root = TestDir::new("hub-dotdot-folder");
    let folder = |parts: &[&str]| {
        parts
            .iter()
            .fold(root.to_path_buf(), |path, part| path.join(part))
            .to_string_lossy()
            .into_owned()
    };
    let server = |name: &str, folder: String| Server {
        name: name.into(),
        endpoint: name.to_lowercase(),
        folder,
        ..Server::default()
    };
    let engine = Engine::new(
        Config {
            servers: vec![
                server("Owner", folder(&["a"])),
                server("Stored", folder(&["b", "..", "a"])),
                server("Fresh", String::new()),
            ],
            ..Config::default()
        },
        false,
    );
    // Both Windows and Linux refuse `..` components in folder paths.
    let why = engine.set_folder("fresh", folder(&["c", "..", "a"]), None).unwrap_err();
    assert!(why.contains("\"..\""), "{why}");
    // A stored `..` path on another profile must not poison unrelated valid folders.
    assert_eq!(engine.folder_owner(&folder(&["d"]), Some(2)), None);
    assert_eq!(engine.set_folder("fresh", folder(&["d"]), None), Ok(()));
    assert_eq!(engine.folder_owner(&folder(&["a"]), Some(2)).as_deref(), Some("Owner"));
}

/// A stopped server that keeps two backups, and what writes its world at a size.
fn small_limit(name: &str) -> (PathBuf, Server, impl Fn(usize)) {
    let (root, server) = startable_alone(name, "a");
    let server = Server {
        tiered_backups: false,
        max_backups: 2,
        ..server
    };
    let saves = server.saves_dir();
    fs::create_dir_all(&saves).unwrap();
    let world = saves.join(format!("{}.ark", server.map));
    (root, server, move |size| fs::write(&world, vec![0; size]).unwrap())
}

fn failures(engine: &Engine, about: &str) -> usize {
    use crate::notices::Tone;
    let notices = lock(&engine.notices);
    notices
        .list()
        .iter()
        .filter(|n| n.tone == Tone::Bad && n.text.contains(about))
        .count()
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        thread::sleep(Duration::from_millis(10));
    }
}

const BIG_WORLD: usize = 8 << 20;

#[test]
fn a_world_that_shrank_is_said_once_and_keeps_older_backups_until_its_owner_answers() {
    let (root, server, world) = small_limit("shrank-said");
    let engine = saving_engine(&root, server.clone());
    let backup = |engine: &Engine| assert!(engine.backup_blocking(0, &server, false, false));
    let kept = || backup::list(&server.backups_dir()).len();
    world(BIG_WORLD);
    (0..3).for_each(|_| backup(&engine));
    assert_eq!((kept(), failures(&engine, "shrank")), (2, 0));
    // Names are a second apart, and one of those above has been given free.
    thread::sleep(Duration::from_secs(3));

    world(BIG_WORLD / 4);
    (0..3).for_each(|_| backup(&engine));
    assert_eq!(kept(), 5, "nothing from before it goes");
    assert_eq!(
        failures(&engine, "The world shrank from 8.0 MB to 2.0 MB. Older backups are being kept."),
        1
    );
    assert!(engine.live()[0].shrank.is_some());

    // The app is opened again: it is found in the backups, and is no news.
    let again = saving_engine(&root, server.clone());
    again.recall_shrank(&server);
    assert_eq!(again.live()[0].shrank, engine.live()[0].shrank);
    assert_eq!(failures(&again, "shrank"), 0);

    let told = engine.world_lost(&server.endpoint).unwrap();
    engine.keep_world_told(&server.endpoint, &told).unwrap();
    wait_for("the answer is taken in", || engine.live()[0].shrank.is_none());
    assert_eq!(kept(), 5, "an answer deletes nothing by itself");
    backup(&engine);
    assert_eq!(kept(), 2);
    assert!(engine.live()[0].shrank.is_none());
    let _ = fs::remove_dir_all(root);
}

/// A start as far as it goes without a real server program.
fn tried_start(engine: &Arc<Engine>) {
    // Later than the backup before it, as names and starts are told apart by the second.
    thread::sleep(Duration::from_millis(1100));
    let error = engine.start(0, None).unwrap_err();
    assert!(error.contains("start"), "{error}");
    assert_eq!(engine.state_of(0), Some(State::Stopped));
    thread::sleep(Duration::from_millis(1100));
}

fn mb(size: f64) -> usize {
    (size * 1024.0 * 1024.0) as usize
}

/// This app closed and opened again: what it saved, with nothing it only had in memory.
fn opened_again(root: &Path) -> Arc<Engine> {
    let path = root.join("settings").join("config.json");
    let config: Config = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let engine = Engine::new(config, false);
    engine.use_test_settings_target(&path);
    engine
}

fn shrank_row(engine: &Engine) -> Option<String> {
    let issues = engine.check_issues();
    let row = issues.iter().find(|issue| issue.id.starts_with("world-shrank:"));
    row.map(|issue| issue.text.clone())
}

/// The sizes are those of a real server of The Island: lost at 63.5 MB and filled with wild dinos again within minutes.
#[test]
fn a_world_lost_before_a_start_is_said_though_the_game_fills_it_again_before_the_first_backup() {
    let (root, server, world) = small_limit("lost-regrown");
    let engine = saving_engine(&root, server.clone());
    let backup = |engine: &Engine| assert!(engine.backup_blocking(0, &server, false, false));
    let list = || backup::list(&server.backups_dir());
    world(mb(63.5));
    backup(&engine);
    let before = list();

    world(mb(3.4));
    tried_start(&engine);
    world(mb(62.8));
    // Closed before anything was compared.
    let engine = opened_again(&root);
    (0..2).for_each(|_| backup(&engine));
    assert!(before[0].0.exists(), "the copy of the lost world");
    assert_eq!(list().len(), 3, "the limit is for those made since");
    let said = "The world shrank from 63.5 MB to 3.4 MB. Older backups are being kept.";
    assert_eq!(failures(&engine, said), 1);

    // Nor does opening the app again end it, and it is no news then.
    let again = opened_again(&root);
    smart_checks::CheckClock::default().tick(&again, Instant::now());
    let row = shrank_row(&again).expect("it stands until it is answered");
    assert!(row.contains("a's world shrank from 63.5 MB to 3.4 MB"), "{row}");
    assert_eq!(failures(&again, said), 0);

    let told = again.world_lost(&server.endpoint).unwrap();
    again.keep_world_told(&server.endpoint, &told).unwrap();
    wait_for("the answer is taken in", || again.live()[0].shrank.is_none());
    tried_start(&again);
    smart_checks::CheckClock::default().tick(&again, Instant::now());
    assert!(again.live()[0].shrank.is_none() && again.config().lost_worlds.is_empty());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_start_without_its_world_is_said_before_any_backup_and_one_with_it_isnt() {
    let (root, server, world) = small_limit("gone-at-start");
    let engine = saving_engine(&root, server.clone());
    let file = server.saves_dir().join(format!("{}.ark", server.map));
    let mut clock = smart_checks::CheckClock::default();
    let start = Instant::now();
    let mut minutes = 0;
    // As the app runs on, a minute at a time.
    let mut settled = |engine: &Engine| {
        wait_for("it is compared", || {
            minutes += 1;
            clock.tick(engine, start + Duration::from_secs(61 * minutes));
            !engine.seen_worlds(&server).iter().any(|seen| seen.was == 0)
        });
        clock.tick(engine, start + Duration::from_secs(61 * (minutes + 1)));
        shrank_row(engine)
    };
    // The first start of all, and one with nothing to compare it with.
    fs::remove_file(&file).ok();
    tried_start(&engine);
    assert_eq!(settled(&engine), None);
    world(BIG_WORLD);
    assert!(engine.backup_blocking(0, &server, false, false));
    tried_start(&engine);
    assert_eq!(settled(&engine), None);
    world(BIG_WORLD / 2);
    tried_start(&engine);
    assert_eq!(settled(&engine), None, "half is no loss");
    assert!(engine.config().lost_worlds.is_empty(), "and nothing is left to remember");

    fs::remove_file(&file).unwrap();
    tried_start(&engine);
    let row = settled(&engine).expect("the world is gone");
    assert!(
        row.starts_with("a's world of 8.0 MB was gone when it started, so its older backups are being kept."),
        "{row}"
    );
    assert_eq!(
        failures(
            &engine,
            "The world of 8.0 MB was gone when the server started. Older backups are being kept."
        ),
        1
    );
    // A restart says nothing more, and neither does the size it has by then.
    world(BIG_WORLD);
    tried_start(&engine);
    assert!(settled(&engine).is_some());
    assert_eq!(failures(&engine, "Older backups are being kept."), 1);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_start_with_a_world_that_was_meant_to_be_small_is_no_loss() {
    let looked = |engine: &Engine| {
        smart_checks::CheckClock::default().tick(engine, Instant::now());
        assert!(!engine.config().lost_worlds.values().flatten().any(|seen| seen.was == 0));
        shrank_row(engine)
    };
    type Meant = fn(&Arc<Engine>, &Server);
    let cases: [(&str, Meant); 4] = [
        ("wiped", |engine, server| {
            engine.wipe(0);
            wait_for("the wipe ends", || {
                let notices = lock(&engine.notices).list().iter().map(|n| n.text.clone()).collect::<Vec<_>>();
                assert_eq!(failures(engine, "Server wipe: not done."), 0, "{notices:?}");
                engine.world_mark(server).is_some() && engine.state_of(0) == Some(State::Stopped)
            });
        }),
        ("restored", |engine, server| engine.accept_world(server)),
        ("another map", |engine, _| engine.config().servers[0].map = "Ragnarok_WP".into()),
        ("no dinos", |engine, _| engine.wild_dinos_cleared("a")),
    ];
    for (n, (what, meant)) in cases.into_iter().enumerate() {
        let (root, server, world) = small_limit(&format!("meant-{n}"));
        let engine = saving_engine(&root, server.clone());
        world(BIG_WORLD);
        assert!(engine.backup_blocking(0, &server, false, false));
        if what != "wiped" {
            world(BIG_WORLD / 8);
        }
        meant(&engine, &server);
        engine.save();
        tried_start(&engine);
        assert_eq!(looked(&engine), None, "{what}");
        world(BIG_WORLD);
        let server = engine.server(0).unwrap();
        fs::create_dir_all(server.saves_dir()).unwrap();
        fs::write(server.saves_dir().join(format!("{}.ark", server.map)), vec![0; BIG_WORLD]).unwrap();
        assert!(engine.backup_blocking(0, &server, false, false));
        assert_eq!(looked(&opened_again(&root)), None, "{what}, a backup later");
        assert_eq!(failures(&engine, "Older backups"), 0, "{what}");
        let _ = fs::remove_dir_all(root);
    }
}

#[test]
fn a_start_never_waits_for_the_backup_drive_and_what_it_found_is_said_once_the_drive_is_back() {
    let (root, server, world) = small_limit("drive-stalled");
    let engine = saving_engine(&root, server.clone());
    world(BIG_WORLD);
    assert!(engine.backup_blocking(0, &server, false, false));
    let mut clock = smart_checks::CheckClock::default();
    let opened = Instant::now();
    clock.tick(&engine, opened);
    let folder = server.backups_dir();
    lock(&STALLED).push(folder.clone());
    world(BIG_WORLD / 8);
    let began = Instant::now();
    tried_start(&engine);
    for minute in 1..20 {
        clock.tick(&engine, opened + Duration::from_secs(61 * minute));
    }
    assert!(began.elapsed() < Duration::from_secs(20), "{:?}", began.elapsed());
    assert_eq!(shrank_row(&engine), None, "nothing is known yet");
    assert_eq!(engine.seen_worlds(&server)[0].was, 0);
    world(BIG_WORLD);
    lock(&STALLED).retain(|there| *there != folder);
    let mut minute = 20;
    wait_for("it is found", || {
        minute += 1;
        clock.tick(&engine, opened + Duration::from_secs(61 * minute));
        engine.live()[0].shrank.is_some()
    });
    assert_eq!(failures(&engine, "The world shrank from 8.0 MB to 1.0 MB."), 1);

    // Opened again with the drive gone quiet once more: the other checks go on, and the loss is still shown.
    lock(&STALLED).push(folder.clone());
    let again = opened_again(&root);
    smart_checks::CheckClock::default().tick(&again, Instant::now());
    assert!(shrank_row(&again).is_some());
    lock(&STALLED).retain(|there| *there != folder);
    let _ = fs::remove_dir_all(root);
}

/// As a start with a pending update, or **Back up now** before a start, makes it.
#[test]
fn a_loss_a_backup_showed_just_before_the_start_stands_though_the_game_fills_the_world_again() {
    let (root, server, world) = small_limit("backed-up-then-started");
    let engine = saving_engine(&root, server.clone());
    let backup = || assert!(engine.backup_blocking(0, &server, false, false));
    world(BIG_WORLD);
    backup();
    backup();
    let before = backup::list(&server.backups_dir());
    world(BIG_WORLD / 8);
    assert!(engine.backup_before_update(0, &server));
    tried_start(&engine);
    world(BIG_WORLD);
    (0..3).for_each(|_| backup());
    assert!(engine.live()[0].shrank.is_some(), "it stands until it is answered");
    assert!(before.iter().all(|(path, _)| path.exists()), "every copy of the lost world");
    assert_eq!(failures(&engine, "Older backups are being kept."), 1);
    // Another start is no other loss, nor is one after the answer.
    tried_start(&engine);
    backup();
    assert_eq!(engine.config().lost_worlds.values().flatten().count(), 1);
    // Backups made in one second are named a second apart, so the last may be dated after the answer.
    thread::sleep(Duration::from_secs(3));
    engine.accept_world(&server);
    world(BIG_WORLD / 8);
    engine.accept_world(&server);
    tried_start(&engine);
    world(BIG_WORLD);
    backup();
    assert!(engine.live()[0].shrank.is_none() && engine.config().lost_worlds.is_empty());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_world_backed_up_and_started_without_its_wild_dinos_is_no_loss() {
    let (root, server, world) = small_limit("no-dinos-backed-up");
    let engine = saving_engine(&root, server.clone());
    let backup = || assert!(engine.backup_blocking(0, &server, false, false));
    world(BIG_WORLD);
    backup();
    engine.wild_dinos_cleared("a");
    world(BIG_WORLD / 8);
    backup();
    tried_start(&engine);
    world(BIG_WORLD);
    backup();
    assert!(engine.live()[0].shrank.is_none());
    assert_eq!(failures(&engine, "Older backups are being kept."), 0);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_missing_world_is_a_loss_however_lately_the_wild_dinos_were_cleared() {
    let (root, server, world) = small_limit("missing-after-dinos");
    let engine = saving_engine(&root, server.clone());
    world(BIG_WORLD);
    assert!(engine.backup_blocking(0, &server, false, false));
    engine.wild_dinos_cleared("a");
    fs::remove_file(server.saves_dir().join(format!("{}.ark", server.map))).unwrap();
    tried_start(&engine);
    world(BIG_WORLD);
    assert!(engine.backup_blocking(0, &server, false, false));
    assert!(engine.live()[0].shrank.is_some());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_backup_folder_that_cant_be_read_is_neither_a_loss_nor_none() {
    let (root, server, world) = small_limit("folder-away");
    let drive = root.join("drive");
    let server = Server {
        backup_dir: drive.to_string_lossy().into_owned(),
        ..server
    };
    fs::create_dir_all(&drive).unwrap();
    let engine = saving_engine(&root, server.clone());
    world(BIG_WORLD);
    assert!(engine.backup_blocking(0, &server, false, false));
    let away = root.join("away");
    fs::rename(&drive, &away).unwrap();
    world(BIG_WORLD / 8);
    tried_start(&engine);
    let looked = |engine: &Engine| {
        smart_checks::CheckClock::default().tick(engine, Instant::now());
        shrank_row(engine)
    };
    assert_eq!(looked(&engine), None);
    assert_eq!(engine.seen_worlds(&server).len(), 1, "it is looked at again");
    fs::rename(&away, &drive).unwrap();
    assert!(looked(&engine).is_some());
    // Away once more, with the loss known.
    fs::rename(&drive, &away).unwrap();
    assert!(looked(&opened_again(&root)).is_some());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_start_is_noted_for_each_profile_of_the_world_and_never_from_what_cant_be_told() {
    let (root, server, world) = small_limit("noted");
    let twin = Server {
        endpoint: "b".into(),
        name: "b".into(),
        ..server.clone()
    };
    let engine = saving_engine(&root, server.clone());
    engine.config().servers.push(twin.clone());
    engine.live().push(Live::default());
    let sizes = |server: &Server| -> Vec<u64> { engine.seen_worlds(server).iter().map(|seen| seen.size).collect() };
    let file = server.saves_dir().join(format!("{}.ark", server.map));
    // One adopted while it runs may be writing its world, or not have begun one.
    engine.note_world(&server, true);
    world(100);
    engine.note_world(&server, true);
    assert_eq!(sizes(&server), Vec::<u64>::new());
    let settled = std::time::SystemTime::now() - Duration::from_secs(90);
    fs::File::options().write(true).open(&file).unwrap().set_modified(settled).unwrap();
    engine.note_world(&server, true);
    assert_eq!((sizes(&server), sizes(&twin)), (vec![100], vec![100]));
    world(200);
    engine.note_world(&server, false);
    assert_eq!(sizes(&twin), [100], "the smallest shows the loss");
    // A folder in place of the world, or an install that is out of reach.
    engine.config().lost_worlds.clear();
    fs::remove_file(&file).unwrap();
    fs::create_dir(&file).unwrap();
    engine.note_world(&server, false);
    fs::remove_dir_all(&root).unwrap();
    engine.note_world(&server, false);
    assert!(engine.config().lost_worlds.is_empty());
}

#[test]
fn a_wipe_from_the_hub_is_no_world_lost() {
    let (root, server, world) = small_limit("shrank-wipe");
    let engine = saving_engine(&root, server.clone());
    world(BIG_WORLD);
    assert!(engine.backup_blocking(0, &server, false, false));
    engine.wipe(0);
    let file = server.saves_dir().join(format!("{}.ark", server.map));
    wait_for("the wipe ends", || !file.exists() && engine.state_of(0) == Some(State::Stopped));
    wait_for("the wipe is taken in", || engine.world_mark(&server).is_some());
    world(BIG_WORLD / 8);
    assert!(engine.backup_blocking(0, &server, false, false));
    assert!(engine.live()[0].shrank.is_none());
    assert_eq!(failures(&engine, "shrank"), 0);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn clearing_the_wild_dinos_is_not_reported_as_a_lost_world_that_day() {
    let (root, server, world) = small_limit("shrank-dinos");
    let engine = saving_engine(&root, server.clone());
    world(BIG_WORLD);
    assert!(engine.backup_blocking(0, &server, false, false));
    engine.live()[0].dinos_cleared = Some(Instant::now());
    world(BIG_WORLD / 4);
    (0..3).for_each(|_| assert!(engine.backup_blocking(0, &server, false, false)));
    assert_eq!(failures(&engine, "shrank"), 0);
    assert_eq!(backup::list(&server.backups_dir()).len(), 4, "but nothing older goes either");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_backup_with_no_room_is_reported_once_and_cleared_by_one_that_works() {
    let (root, server, world) = small_limit("no-room");
    let engine = saving_engine(&root, server.clone());
    world(BIG_WORLD);
    let run = |kind: BackupKind| {
        engine.live()[0].backing_up = true;
        let made = engine
            .backup_picked(0, &server, kind != BackupKind::Timed, false, false, false, None)
            .is_some();
        engine.backup_ended(0, &server, kind, Local::now(), Ok((made, None)));
        made
    };
    DRIVE_FREE.set(Some(1 << 20));
    assert!(!run(BackupKind::Timed) && !run(BackupKind::Timed));
    assert_eq!(failures(&engine, "World backup skipped. Drive "), 1);
    assert_eq!(failures(&engine, "1.0 MB free and it needs about"), 1);
    assert!(engine.live()[0].no_room.is_some());
    assert!(backup::list(&server.backups_dir()).is_empty());

    // Somebody at the window is told there and then.
    assert!(!run(BackupKind::Manual));
    let said = |engine: &Engine| {
        lock(&engine.toasts)
            .iter()
            .any(|t| t.text.starts_with("No backup was made. Drive ") && t.tone == crate::notices::Tone::Bad)
    };
    assert!(said(&engine));
    assert_eq!(failures(&engine, "No backup was made"), 0);

    // A drive that says it has nothing free, as some network drives do, or doesn't answer stops nothing.
    DRIVE_FREE.set(Some(0));
    assert!(run(BackupKind::Timed));
    assert!(engine.live()[0].no_room.is_none());
    let key = Engine::failure_notice_key(&server.endpoint, BACKUP_ROOM);
    assert!(!lock(&engine.notices).keys().any(|there| there == key));
    DRIVE_FREE.set(None);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_backup_in_line_holds_nothing_and_can_be_called_off() {
    let (root, server, world) = small_limit("in-line");
    let engine = saving_engine(&root, server.clone());
    world(1 << 10);
    let turns = [
        engine.backup_line.try_enter(false, "x").unwrap(),
        engine.backup_line.try_enter(false, "y").unwrap(),
    ];
    let kind = |engine: &Engine| engine.live()[0].backup_waiting.as_ref().map(|waiting| waiting.kind);
    let backups = || backup::list(&server.backups_dir()).len();

    engine.live()[0].state = State::Running;
    engine.backup_as(0, Some("a"), BackupKind::Timed).unwrap();
    assert!(kind(&engine) == Some(BackupKind::Timed));
    assert!(!engine.live()[0].backing_up && engine.live()[0].free_of_file_work());
    assert!(!engine.file_work_running(), "closing the app doesn't wait for the timer's");
    engine.drop_waiting_timed_backups();
    wait_for("the timer's is dropped", || kind(&engine).is_none());

    // One asked for takes the place of the timer's, and there is one at a time.
    engine.backup_as(0, Some("a"), BackupKind::Timed).unwrap();
    engine.backup_as(0, Some("a"), BackupKind::Manual).unwrap();
    assert!(engine.backup_as(0, Some("a"), BackupKind::Manual).is_err());
    engine.backup_as(0, Some("a"), BackupKind::Timed).unwrap();
    thread::sleep(Duration::from_millis(600));
    assert!(
        kind(&engine) == Some(BackupKind::Manual),
        "the one it replaced clears only its own place"
    );
    engine.drop_waiting_timed_backups();
    assert!(engine.file_work_running());
    assert!(engine.cancel_waiting_backup(0) && !engine.cancel_waiting_backup(0));
    wait_for("it is called off", || kind(&engine).is_none());
    assert_eq!(backups(), 0);

    // The timer's is for a running server only.
    engine.backup_as(0, Some("a"), BackupKind::Timed).unwrap();
    engine.live()[0].state = State::Stopped;
    wait_for("its server stopped", || kind(&engine).is_none());

    engine.backup_as(0, Some("a"), BackupKind::Manual).unwrap();
    drop(turns);
    wait_for("its turn comes", || backups() == 1 && !engine.live()[0].backing_up);
    assert!(kind(&engine).is_none());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn an_answer_settles_only_the_loss_it_was_given_for() {
    let (root, server, world) = small_limit("shrank-twice");
    const WORLD: usize = 4 << 20;
    let engine = saving_engine(&root, server.clone());
    let backup = |size: usize| {
        world(size);
        // Names and answers are a second apart.
        thread::sleep(Duration::from_millis(1100));
        assert!(engine.backup_blocking(0, &server, false, false));
    };
    let lost = || engine.world_lost("a");
    assert_eq!(lost(), None);
    let first = backup::Shrank {
        was: 4 << 20,
        now: 3 << 19,
        since: Local::now(),
        kept: 1 << 20,
        trimmed: false,
        at_start: false,
        dinos: false,
    };
    let later = backup::Shrank {
        kept: 2 << 20,
        ..first.clone()
    };
    assert!(later.same_loss(&first), "another backup of the same world is no new loss");

    // Lost again while the question was open.
    let second = backup::Shrank {
        was: first.now,
        now: 1 << 19,
        ..first.clone()
    };
    engine.live()[0].shrank = Some(second.clone());
    let refused = engine.keep_world_told("a", &first).unwrap_err();
    assert!(refused.contains("changed after you were asked"), "{refused}");
    assert_eq!(lost(), Some(second.clone()));
    assert!(engine.config().world_marks.is_empty(), "nothing was settled");
    assert_eq!(engine.keep_world_told("gone", &second), Err(LIST_MOVED.into()));
    engine.keep_world_told("a", &second).unwrap();
    assert_eq!(lost(), None);
    assert!(engine.keep_world_told("a", &second).is_err(), "answered already");

    // Lost again with no backup yet to show it: the answer isn't for that one, so the next backup tells of it.
    backup(WORLD);
    backup(WORLD / 8 * 3);
    let third = lost().unwrap();
    world(WORLD / 8);
    engine.keep_world_told("a", &third).unwrap();
    backup(WORLD / 8);
    assert_eq!(lost().map(|shrank| shrank.now), Some(WORLD as u64 / 8));

    // Long past, nothing is left to answer.
    engine.live()[0].shrank.as_mut().unwrap().trimmed = true;
    assert_eq!(lost(), None);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_backup_is_cancelled_by_its_servers_id_only_while_it_waits() {
    let (root, server, world) = small_limit("cancel-by-id");
    let engine = saving_engine(&root, server.clone());
    world(1 << 10);
    let said = |id: &str| engine.cancel_backup_of(id).unwrap_err();
    assert!(said("a").contains("is waiting for its turn, so there is nothing to cancel"));
    assert_eq!(said("gone"), LIST_MOVED);
    let turns = ["x", "y"].map(|other| engine.backup_line.try_enter(false, other).unwrap());
    engine.backup_as(0, Some("a"), BackupKind::Manual).unwrap();
    engine.cancel_backup_of("a").unwrap();
    wait_for("it leaves the line", || engine.live()[0].backup_waiting.is_none());
    assert!(backup::list(&server.backups_dir()).is_empty());
    engine.live()[0].backing_up = true;
    assert!(said("a").contains("has already started, so it can't be cancelled. Wait for it to finish."));
    drop(turns);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_backup_asked_for_that_cannot_be_made_at_its_turn_is_told_as_bad_news() {
    let (root, server, world) = small_limit("turn-refused");
    let engine = saving_engine(&root, server.clone());
    world(1 << 10);
    let turns = ["x", "y"].map(|other| engine.backup_line.try_enter(false, other).unwrap());
    engine.backup_as(0, Some("a"), BackupKind::Manual).unwrap();
    engine.live()[0].backing_up = true;
    drop(turns);
    wait_for("its turn comes", || {
        told(&engine, "No backup was made. A backup or another task") == 1
    });
    assert!(lock(&engine.toasts)
        .iter()
        .any(|toast| toast.text.starts_with("No backup was made") && toast.tone == crate::notices::Tone::Bad));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn the_backup_before_an_update_is_kept_outside_the_limit() {
    let (root, server, world) = small_limit("before-update");
    let engine = saving_engine(&root, server.clone());
    world(1 << 10);
    assert!(engine.backup_before_update(0, &server));
    (0..4).for_each(|_| assert!(engine.backup_blocking(0, &server, false, false)));
    let counts = backup::counts(&server.backups_dir(), &server.map, &server.endpoint, None);
    assert_eq!((counts.counted, counts.before_update.0), (2, 1));
    assert_eq!(backup::list(&server.backups_dir()).len(), 3);
    let _ = fs::remove_dir_all(root);
}

/// `engine` as it is once this app has been closed and opened: only the notices in the bell are left.
fn forget_run(engine: &Engine) {
    engine.live()[0].failing.clear();
    engine.live()[0].shrank = None;
    lock(&engine.toasts).clear();
}

fn told(engine: &Engine, about: &str) -> usize {
    lock(&engine.toasts).iter().filter(|toast| toast.text.contains(about)).count()
}

#[test]
fn what_the_bell_still_says_of_backups_is_not_told_again_after_a_restart_of_the_app() {
    let (root, server, world) = small_limit("said-before");
    let engine = saving_engine(&root, server.clone());
    let backup = |engine: &Engine| assert!(engine.backup_blocking(0, &server, false, false));
    world(BIG_WORLD);
    backup(&engine);
    world(BIG_WORLD / 4);
    backup(&engine);
    assert_eq!(told(&engine, "shrank"), 1);
    let row = |engine: &Engine| {
        let issues = engine.check_issues();
        issues
            .iter()
            .find(|issue| issue.id.starts_with("world-shrank:"))
            .map(|issue| issue.id.clone())
    };
    smart_checks::CheckClock::default().tick(&engine, Instant::now());
    let id = row(&engine).expect("a row in the bell");
    let raised = || {
        lock(&engine.notices)
            .list()
            .iter()
            .filter(|n| n.text.contains("world shrank from"))
            .map(|n| n.at)
            .collect::<Vec<_>>()
    };
    let before = raised();

    forget_run(&engine);
    // Its first look finds the loss again, so the bell's row neither goes nor comes back as news.
    smart_checks::CheckClock::default().tick(&engine, Instant::now());
    assert_eq!(row(&engine), Some(id));
    assert_eq!(raised(), before);
    backup(&engine);
    assert_eq!(told(&engine, "shrank"), 0);

    let skipped = |engine: &Engine| {
        DRIVE_FREE.set(Some(1 << 20));
        engine.live()[0].backing_up = true;
        assert!(engine.backup_picked(0, &server, false, false, false, false, None).is_none());
        engine.backup_ended(0, &server, BackupKind::Timed, Local::now(), Ok((false, None)));
        DRIVE_FREE.set(None);
    };
    skipped(&engine);
    assert_eq!(told(&engine, "World backup skipped"), 1);
    forget_run(&engine);
    skipped(&engine);
    assert_eq!(told(&engine, "World backup skipped"), 0);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn an_answer_given_while_the_clock_ran_ahead_hides_no_later_loss() {
    let (root, server, world) = small_limit("mark-ahead");
    let engine = saving_engine(&root, server.clone());
    let backup = || assert!(engine.backup_blocking(0, &server, false, false));
    world(BIG_WORLD);
    engine.accept_world(&server);
    assert!(engine.world_mark(&server).is_some());
    for mark in engine.config().world_marks.values_mut() {
        mark.at += 365 * 24 * 60 * 60;
    }
    (0..2).for_each(|_| backup());
    assert!(engine.config().world_marks.is_empty(), "or it would count once its date came");
    world(BIG_WORLD / 4);
    (0..3).for_each(|_| backup());
    assert_eq!(failures(&engine, "shrank"), 1);
    assert_eq!(backup::list(&server.backups_dir()).len(), 5);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_backup_failure_noted_while_the_clock_ran_ahead_silences_no_later_one() {
    let (root, server, _) = small_limit("failed-ahead");
    let engine = saving_engine(&root, server);
    engine.live()[0].backups_failing = vec![(BackupFault::Location, Local::now() + chrono::TimeDelta::days(9))];
    engine.backup_failed(0, BackupFault::Location, "The timed backup failed");
    assert_eq!(failures(&engine, "The timed backup failed"), 1);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_wipe_by_an_earlier_version_is_not_shown_as_a_lost_world_but_one_lost_since_is() {
    let (root, server, world) = small_limit("wiped-before");
    let engine = saving_engine(&root, server.clone());
    let backup = |manual: bool| {
        // Backups made in one second are named a second apart.
        thread::sleep(Duration::from_millis(1100));
        assert!(engine.backup_blocking(0, &server, manual, manual));
    };
    let list = || backup::list(&server.backups_dir()).len();
    let row = |engine: &Engine| {
        engine.live()[0].shrank = None;
        engine.recall_shrank(&server);
        engine.live()[0].shrank.is_some()
    };
    world(BIG_WORLD);
    backup(false);
    backup(true);
    world(BIG_WORLD / 8);
    backup(false);
    assert!(row(&engine), "made since this version began to look");
    // As if both came before it did.
    engine.config().worlds_watched_since = Some(Local::now().timestamp() + 2);
    thread::sleep(Duration::from_millis(1100));
    assert!(!row(&engine));
    backup(false);
    assert!(engine.live()[0].shrank.is_none());
    backup(false);
    backup(false);
    assert_eq!(list(), 5, "but what is older stays");

    // The same steps again, with a world lost right after a backup by hand.
    engine.accept_world(&server);
    world(BIG_WORLD);
    backup(false);
    backup(true);
    world(BIG_WORLD / 8);
    backup(false);
    assert!(engine.live()[0].shrank.is_some() && row(&engine));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_world_copied_in_from_another_install_is_no_world_lost() {
    let (root, server, world) = small_limit("copied-in");
    let engine = saving_engine(&root, server.clone());
    world(BIG_WORLD);
    let source = root.join("from");
    let theirs = Server {
        folder: source.to_string_lossy().into_owned(),
        ..server.clone()
    };
    for folder in [theirs.saves_dir(), theirs.ini_dir()] {
        fs::create_dir_all(folder).unwrap();
    }
    fs::write(
        theirs.ini_dir().join("GameUserSettings.ini"),
        "[SessionSettings]\nSessionName=Theirs\n",
    )
    .unwrap();
    fs::write(theirs.saves_dir().join(format!("{}.ark", server.map)), "their world").unwrap();
    engine.import_files(&server.endpoint, source, false).unwrap().join().unwrap();
    let mark = engine.world_mark(&server).expect("it is the one its owner wants");
    assert_eq!(mark.size, "their world".len() as u64);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_safety_backup_waits_its_turn_like_any_other() {
    let (root, server, world) = small_limit("safety-turn");
    let engine = saving_engine(&root, server.clone());
    world(1 << 10);
    let turns = ["x", "y"].map(|other| engine.backup_line.try_enter(true, other).unwrap());
    let safety = {
        let (engine, server) = (engine.clone(), server.clone());
        thread::spawn(move || engine.backup_blocking(0, &server, false, false))
    };
    thread::sleep(Duration::from_millis(700));
    assert!(backup::list(&server.backups_dir()).is_empty(), "two are being written");
    drop(turns);
    assert!(safety.join().unwrap());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn closing_the_app_takes_timed_backups_out_of_the_line_and_a_change_of_mind_puts_them_back_soon() {
    let (root, server, world) = small_limit("exit-line");
    let engine = saving_engine(&root, server.clone());
    world(1 << 10);
    let _turns = ["x", "y"].map(|other| engine.backup_line.try_enter(true, other).unwrap());
    let later = Instant::now() + Duration::from_secs(60 * 60);
    let wait = || {
        engine.live()[0].state = State::Running;
        engine.backup_as(0, Some("a"), BackupKind::Timed).unwrap();
        engine.live()[0].next_backup = Some(later);
    };
    let gone = || wait_for("it leaves the line", || engine.live()[0].backup_waiting.is_none());
    wait();
    let exit = crate::host_runtime::ExitCoordinator::new(engine.clone());
    exit.wait_for_file_work_at(1.0);
    exit.poll_at(2.0, false);
    exit.cancel();
    gone();
    assert!(engine.live()[0].next_backup.unwrap() <= Instant::now() + BACKUP_RETRY);
    // One its owner cancels waits for its next time.
    wait();
    assert!(engine.cancel_waiting_backup(0));
    gone();
    assert_eq!(engine.live()[0].next_backup, Some(later));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_backup_held_up_by_a_drive_says_so_once_in_its_console() {
    let (root, server, world) = small_limit("slow-line");
    let engine = saving_engine(&root, server.clone());
    world(1 << 10);
    let hung = [server.endpoint.as_str(), "gone"].map(|other| engine.backup_line.try_enter(true, other).unwrap());
    let console = |about: &str| engine.live()[0].log.iter().filter(|line| line.contains(about)).count();
    let look = || smart_checks::CheckClock::default().tick(&engine, Instant::now());
    look();
    assert_eq!(console("15 minutes"), 0);
    engine.backup_line.set_stuck_for_test(Duration::ZERO);
    look();
    look();
    assert_eq!(console("This backup has been running for 15 minutes"), 1);
    drop(hung);
    let _ = fs::remove_dir_all(root);
}

#[cfg(feature = "desktop")]
#[test]
fn remote_copies_hear_of_a_lost_world_and_their_trouble_reaches_the_bell() {
    let (root, server, world) = small_limit("remote-told");
    let engine = saving_engine(&root, server.clone());
    engine.offsite.set_automatic_for_test("a folder", None);
    let backup = |size: usize| {
        world(size);
        assert!(engine.backup_blocking(0, &server, false, false));
    };
    let waiting = || engine.offsite.status().pending;
    backup(BIG_WORLD);
    backup(BIG_WORLD);
    assert_eq!(waiting(), 1, "only the newest is worth sending");
    backup(BIG_WORLD / 4);
    backup(BIG_WORLD / 4);
    assert_eq!(waiting(), 2, "and the last from before a world shrank");

    let look = || smart_checks::CheckClock::default().tick(&engine, Instant::now());
    look();
    assert_eq!(failures(&engine, "Copying backups to"), 0);
    engine.offsite.set_automatic_for_test("a folder", Some(&server.endpoint));
    look();
    assert_eq!(failures(&engine, "Copying backups to"), 1);
    let _ = fs::remove_dir_all(root);
}
