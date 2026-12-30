//! Every pop-up, one row of a table each: what it asks, its buttons, what its main button does, and that
//! backing out does nothing.
use super::*;
use crate::paths::{own_dir, OwnDir};
use crate::ui::tests::{click_named, confirm_named, dialog_frames, draw_headless, test_app, Drawn, TALL};

/// One pop-up.
struct Row {
    kind: &'static str,
    /// Sets the app up and gives the question. The folder is this run's own.
    ask: fn(&mut App, &Path) -> Dialog,
    /// What it says, title first.
    says: &'static [&'static str],
    /// The button that does it.
    main: &'static str,
    /// The button that backs out.
    back: &'static str,
    /// Whether the main button closes it.
    closes: bool,
    /// What the main button does, seen from outside the pop-up.
    done: fn(&App, &Path) -> bool,
}

/// A new variant has no name here until it has a row below.
fn kind(dialog: &Dialog) -> &'static str {
    match dialog {
        Dialog::Stop(..) => "Stop",
        Dialog::Kill(..) => "Kill",
        Dialog::NoRcon(..) => "NoRcon",
        Dialog::ConfirmClose => "ConfirmClose",
        Dialog::Notice(..) => "Notice",
        Dialog::ImportIni { .. } => "ImportIni",
        Dialog::StartWipes { .. } => "StartWipes",
        Dialog::ConfirmBan { .. } => "ConfirmBan",
        Dialog::ConfirmUnban { .. } => "ConfirmUnban",
        Dialog::ConfirmPreset { .. } => "ConfirmPreset",
        Dialog::ClearDownloads(..) => "ClearDownloads",
        Dialog::Rollback { .. } => "Rollback",
        Dialog::RemoveHook(..) => "RemoveHook",
        Dialog::SwitchAll { .. } => "SwitchAll",
        Dialog::ResetEvents(..) => "ResetEvents",
        Dialog::RemoveProfile { .. } => "RemoveProfile",
        Dialog::RemoveShared { .. } => "RemoveShared",
        Dialog::UnsavedRaw { .. } => "UnsavedRaw",
        Dialog::DeleteCache => "DeleteCache",
        Dialog::CleanMods(..) => "CleanMods",
        Dialog::UndoRestore { .. } => "UndoRestore",
        Dialog::KeepWorld { .. } => "KeepWorld",
        Dialog::Stagger { .. } => "Stagger",
        Dialog::ConfirmDinoWipe { .. } => "ConfirmDinoWipe",
        Dialog::KillAll => "KillAll",
        Dialog::Wipe(..) => "Wipe",
        Dialog::Remove { .. } => "Remove",
        Dialog::MoveFolder { .. } => "MoveFolder",
        Dialog::CopyServer { .. } => "CopyServer",
        Dialog::RemoveApi(..) => "RemoveApi",
        Dialog::Restore { .. } => "Restore",
        Dialog::ResetMods { .. } => "ResetMods",
        Dialog::RemoveMods(..) => "RemoveMods",
        Dialog::RemoveMod { .. } => "RemoveMod",
        Dialog::ImportMods { .. } => "ImportMods",
        Dialog::CopyList { .. } => "CopyList",
        Dialog::KillCluster(..) => "KillCluster",
        Dialog::ResetPage { .. } => "ResetPage",
        Dialog::MessagePlayer { .. } => "MessagePlayer",
        Dialog::CopyToAll { .. } => "CopyToAll",
        Dialog::Monitor { .. } => "Monitor",
        Dialog::ImportAdmins { .. } => "ImportAdmins",
        Dialog::ConfirmAdmin { .. } => "ConfirmAdmin",
        Dialog::UpdateAll { .. } => "UpdateAll",
        Dialog::Bulk { .. } => "Bulk",
        Dialog::ImportFiles { .. } => "ImportFiles",
        Dialog::CopySettings { .. } => "CopySettings",
        Dialog::CopyGameSettings { .. } => "CopyGameSettings",
        Dialog::CopyMods { .. } => "CopyMods",
        Dialog::FindPlayer { .. } => "FindPlayer",
        Dialog::SettingsHistory { .. } => "SettingsHistory",
        Dialog::ModWarning { .. } => "ModWarning",
        Dialog::Recovery { .. } => "Recovery",
    }
}

fn id_of(app: &App, index: usize) -> String {
    app.engine.config().servers[index].endpoint.clone()
}

fn player() -> (String, String) {
    ("a".repeat(32), "Rex".to_string())
}

fn targets() -> Vec<(usize, String, bool)> {
    vec![(1, "Ragnarok Cluster".to_string(), true)]
}

fn saved_copy(dir: &Path) -> SavedSettings {
    SavedSettings {
        path: dir.join("none.json"),
        when: chrono::NaiveDate::from_ymd_opt(2026, 11, 1).unwrap().into(),
        servers: 2,
        size: 9,
    }
}

fn running(app: &App) {
    app.engine.live()[0].state = State::Running;
}

fn banned(app: &App) -> bool {
    let list = app.engine.config().servers[0].ban_list();
    crate::banlist::read(&list).is_ok_and(|ids| ids.contains(&player().0))
}

fn toasted(app: &App, text: &str) -> bool {
    crate::engine::lock(&app.engine.toasts)
        .iter()
        .any(|toast| toast.text.contains(text))
}

/// A force stop was asked of the first server.
fn forced(app: &App, _: &Path) -> bool {
    app.engine.live()[0].exit_asked
}

/// Nothing to see but the pop-up going.
fn nothing(_: &App, _: &Path) -> bool {
    true
}

fn row(
    kind: &'static str,
    ask: fn(&mut App, &Path) -> Dialog,
    says: &'static [&'static str],
    main: &'static str,
    done: fn(&App, &Path) -> bool,
) -> Row {
    Row {
        kind,
        ask,
        says,
        main,
        back: "Cancel",
        closes: true,
        done,
    }
}

fn rows() -> Vec<Row> {
    vec![
        row("Stop", |app, _| { (app.view, app.page) = (View::Server(0), Page::Overview); Dialog::stop(Some(0), false) },
            &["Stop The Island PvE\n0 players online on 0 running servers: none\n", "Change the countdown wording\n", "\nStop\nCancel\n"], "Stop", |app, _| app.page == Page::Console),
        row("Kill", |app, _| { running(app); Dialog::Kill(0) },
            &["Force stop The Island PvE?\nThe server is closed instantly without saving, so progress since the last save is lost.\n"], "Force stop", forced),
        Row { back: "Leave it running", ..row("NoRcon", |app, _| { let config = app.engine.config(); let live = app.engine.live(); Dialog::NoRcon(crate::engine::RunKey::capture(0, &config.servers[0], &live[0])) },
            &["Can't reach The Island PvE\nThe server's console isn't answering"], "Force stop", |app, _| toasted(app, "That server run already ended; nothing was stopped")) },
        Row { back: "Keep it open", ..row("ConfirmClose", |_, _| Dialog::ConfirmClose,
            &["Close Ark Server Hub?\n", "Stop servers and close stops each running server", "Keep it open\nStop servers and close\nClose anyway\nRun in the background\n"], "Close anyway", |app, _| app.close_confirmed) },
        Row { back: "OK", ..row("Notice", |_, _| Dialog::Notice("Mind the gap".into()), &["Please read this\nMind the gap\nOK\n"], "OK", nothing) },
        row("ImportIni", |app, _| { app.settings.loaded_for = Some(0); Dialog::ImportIni { index: 0, endpoint: id_of(app, 0), file: "Game.ini", text: "[a]\nb=1\n".into(), review: Box::new(crate::ui::game_settings::IniReview { lines: 1, ..Default::default() }), approvals: [false; 2] } },
            &["Replace Game.ini on The Island PvE?\n1 setting line"], "Replace it", |app, _| toasted(app, "Game.ini imported")),
        row("StartWipes", |app, _| { app.engine.config().servers[0].restart_enabled = true; Dialog::StartWipes { index: 0, first: None } },
            &["Start wiping The Island PvE?\nFirst wipe on\n", "The world of The Island PvE is first wiped on "], "Start wiping", |app, _| app.engine.config().servers[0].next_wipe.is_some()),
        row("ConfirmBan", |_, _| Dialog::ConfirmBan { index: 0, id: player().0, name: player().1 },
            &["Ban Rex?\nThey can't join The Island PvE again until you unban them on the Banned tab.\nBan\nBan on every server\nCancel\n"], "Ban", |app, _| banned(app)),
        row("ConfirmUnban", |app, _| { let list = app.engine.config().servers[0].ban_list(); std::fs::create_dir_all(list.parent().unwrap()).unwrap(); std::fs::write(&list, crate::banlist::added("", &player().0)).unwrap(); assert!(banned(app)); Dialog::ConfirmUnban { index: 0, id: player().0, name: player().1 } },
            &["Unban Rex?\nThey can join The Island PvE again.\nUnban\nUnban on every server\nCancel\n"], "Unban", |app, _| !banned(app)),
        row("ConfirmPreset", |app, _| { app.settings.loaded_for = Some(0); app.settings.loaded_endpoint = Some(id_of(app, 0)); app.preset_dialog(0, 1) },
            &["Use Relaxed rates on The Island PvE?\nDouble XP and harvesting"], "Use these rates", |app, _| toasted(app, "Relaxed rates applied")),
        row("ClearDownloads", |_, _| Dialog::ClearDownloads(0),
            &["Clear stuck downloads of The Island PvE?\nThis deletes Steam's own data"], "Clear them", |app, _| toasted(app, "Steam download files cleared")),
        // With no install folder it is refused before Steam is needed.
        row("Rollback", |app, _| { app.engine.config().servers[0].folder.clear(); Dialog::Rollback { index: 0, manifest: "123456789".into(), stop_auto: false } },
            &["Roll back The Island PvE to an older version?\n", "\nTurn off automatic game updates for this server and any others on the same install\n"], "Roll back", |app, _| toasted(app, "Choose an install folder for The Island PvE first")),
        row("RemoveHook", |app, _| { app.engine.config().hooks.push(crate::config::NamedHook { name: "Raid".into(), ..Default::default() }); Dialog::RemoveHook(0) },
            &["Remove this link?\nAlerts sent to Raid will stop on every server"], "Remove link", |app, _| app.engine.config().hooks.is_empty()),
        row("SwitchAll", |_, _| Dialog::SwitchAll { switch: crate::ui::home::Switch::AutoUpdate, cluster: None },
            &["Auto update all servers?\n2 servers will change."], "Change 2 servers", |app, _| app.engine.config().servers.iter().all(|s| s.auto_update)),
        row("ResetEvents", |app, _| { app.engine.config().servers[0].events.clear(); Dialog::ResetEvents(0) },
            &["Reset the yearly events on The Island PvE?\nEvery event goes back"], "Reset them", |app, _| !app.engine.config().servers[0].events.is_empty()),
        row("RemoveProfile", |app, _| { app.engine.config().servers[0].dynamic_profiles = vec![crate::config::DynamicProfile { id: "p".into(), name: "Weekend".into(), ..Default::default() }]; Dialog::RemoveProfile { server: id_of(app, 0), id: "p".into() } },
            &["Remove Weekend?\nIts settings are deleted"], "Remove", |app, _| app.engine.config().servers[0].dynamic_profiles.is_empty()),
        row("RemoveShared", |app, _| { app.engine.config().shared_profiles.push(crate::config::SharedProfile { id: "s".into(), name: "Boosted".into(), ini: String::new(), tuning: String::new() }); Dialog::RemoveShared { id: "s".into() } },
            &["Remove Boosted?\nNo server uses it.\n"], "Remove", |app, _| app.engine.config().shared_profiles.is_empty()),
        Row { back: "Keep editing", ..row("UnsavedRaw", |app, _| { app.settings.draft_for_test(); Dialog::UnsavedRaw { endpoint: app.endpoint_of(1).unwrap(), destination: None } },
            &["Discard your unsaved edits?\nThe Raw files or Game data tab"], "Discard them", |app, _| app.view == View::Server(1) && !app.settings.raw_unsaved()) },
        row("DeleteCache", |app, dir| { app.engine.config().servers_folder = dir.display().to_string(); Dialog::DeleteCache },
            &["Delete the shared download?\nThis frees space"], "Delete it", |app, _| toasted(app, "Shared download deleted")),
        row("CleanMods", |_, _| Dialog::CleanMods(0),
            &["Clean up the mods folder of The Island PvE?\nThis deletes files for mods"], "Clean up", |app, _| toasted(app, "No unused mod folders to remove")),
        row("UndoRestore", |app, _| Dialog::UndoRestore { index: 0, endpoint: id_of(app, 0) },
            &["Undo the last restore on The Island PvE?\nThat restore was "], "Undo restore", |app, _| toasted(app, "Undo failed: There is no restore to undo")),
        row("KeepWorld", |app, _| {
            let lost = crate::backup::Shrank { was: 412 << 20, now: 38 << 20, since: chrono::Local::now(), kept: 0, trimmed: false, at_start: false, dinos: false };
            app.engine.live()[0].shrank = Some(lost.clone());
            Dialog::KeepWorld { endpoint: id_of(app, 0), check: "world-shrank:1".into(), lost }
        },
            &["Keep the new world of The Island PvE?\nThe Island PvE's world shrank from 412.0 MB to 38.0 MB. Keep the new world only if you started it over.\n", "later backups can push out those made before "], "Keep the new world", |app, _| app.engine.live()[0].shrank.is_none()),
        row("Stagger", |app, _| { app.engine.config().servers[0].restart_enabled = true; Dialog::Stagger { index: 0, cluster_only: false } },
            &["Copy the restart schedule of The Island PvE?\nThis replaces the restart schedule on all your other servers", "Ragnarok Cluster: every day at 04:30."], "Copy", |app, _| app.engine.config().servers[1].restart_time == "04:30"),
        Row { closes: false, ..row("ConfirmDinoWipe", |app, _| Dialog::ConfirmDinoWipe { index: 0, endpoint: id_of(app, 0) },
            &["Destroy all wild dinos on The Island PvE?\nEvery wild dino on the map is removed"], "Destroy them", |app, _| toasted(app, "The server isn't running")) },
        row("KillAll", |app, _| { running(app); Dialog::KillAll },
            &["Force stop every server?\nEvery server closes instantly without saving"], "Force stop all", forced),
        row("Wipe", |_, _| Dialog::Wipe(0),
            &["Wipe The Island PvE?\nA full backup is made first"], "Wipe world", |app, _| toasted(app, "World wiped. A backup was kept.")),
        row("Remove", |app, _| Dialog::remove(1, &app.engine.server(1).unwrap()),
            &["Remove Ragnarok Cluster?\nThe server leaves this app.\nAlso delete its install folder (only if safe and not shared)\nIts files stay on your drive"], "Remove", |app, _| app.engine.config().servers.len() == 1),
        Row { closes: false, ..row("MoveFolder", |app, _| Dialog::MoveFolder { index: 0, target: app.engine.server(1).unwrap().folder, asked: Default::default() },
            &["Move or rename the folder of The Island PvE\nPick the new full path."], "Move", |app, _| matches!(&app.dialog, Some(Dialog::MoveFolder { asked, .. }) if asked.problem.is_some())) },
        // Saving is off in these tests, so this says so and stays up, and the one below stops before any file.
        Row { closes: false, ..row("CopyServer", |_, dir| Dialog::CopyServer { index: 0, name: "Twin".into(), folder: dir.join("twin").display().to_string(), with_files: false, asked: Default::default() },
            &["Copy The Island PvE\nMakes a new server with the same settings.", "The copy starts empty."], "Copy", |app, _| app.engine.config().servers.len() == 3 && matches!(&app.dialog, Some(Dialog::CopyServer { asked, .. }) if asked.problem.is_some())) },
        row("RemoveApi", |app, _| Dialog::RemoveApi(0, Box::new(app.engine.server(0).unwrap())),
            &["Remove ArkAPI?\nThis deletes all plugins and their settings from The Island PvE's install."], "Remove", |app, _| toasted(app, "no ArkAPI files were removed")),
        row("Restore", |app, dir| Dialog::Restore { index: 0, endpoint: id_of(app, 0), path: dir.join("none.zip"), preview: Ok(RestorePreview { files: vec!["TheIsland_WP.ark".into()], owner: Some(id_of(app, 0)), ..Default::default() }), pick: 0, one: String::new(), search: String::new(), allow_other: false, loading: None },
            &["Restore a backup on The Island PvE\nnone.zip\nOpen the backup\nNo settings, mod or cluster files in this backup.\nWhole server\n", "Cluster data\n", "\nCancel\nRestore everything\n"], "Restore everything",|app, _| toasted(app, "That archive is not in this server's current backup folder.")),
        row("ResetMods", |app, _| Dialog::ResetMods { index: 0, endpoint: id_of(app, 0) },
            &["Download all mods of The Island PvE again?\nOnly mod files this launch can fetch"], "Reset mods", |app, _| toasted(app, "Removed 0 mod folders")),
        row("RemoveMods", |app, _| { app.engine.config().servers[0].mods = vec![7]; Dialog::RemoveMods(0) },
            &["Remove every mod from The Island PvE?\nThe list is cleared"], "Remove all", |app, _| app.engine.config().servers[0].mods.is_empty()),
        row("RemoveMod", |app, _| { app.engine.config().servers[0].mods = vec![7, 8]; Dialog::RemoveMod { index: 0, id: 7, name: "Mod Seven".into() } },
            &["Remove Mod Seven?\nIt comes off the list of The Island PvE."], "Remove", |app, _| app.engine.config().servers[0].mods == [8]),
        row("ImportMods", |app, _| Dialog::ImportMods { index: 0, endpoint: id_of(app, 0), list: vec![(9, "Nine".into())], marks: Default::default(), source: None, with_files: false },
            &["Import 1 mod into The Island PvE?\n", "Add to the list\nReplace the list\nCancel\n"], "Add to the list", |app, _| app.engine.config().servers[0].mods == [9]),
        row("CopyList", |_, _| Dialog::CopyList { index: 0, what: "ban list", path: Server::ban_list, targets: targets() },
            &["Copy the ban list to which servers?\nRagnarok Cluster\n", "\nMerge\nReplace\nCancel\n"], "Merge", |app, _| toasted(app, "Could not read the source ban list")),
        row("KillCluster", |app, _| { app.engine.config().servers[0].cluster_id = "c".into(); running(app); Dialog::KillCluster("c".into()) },
            &["Force stop cluster c?\nEvery server in it closes instantly"], "Force stop cluster", forced),
        row("ResetPage", |app, _| { app.settings.loaded_for = Some(0); app.settings.loaded_endpoint = Some(id_of(app, 0)); app.settings.replace_file("GameUserSettings.ini", "[ServerSettings]\nDinoCountMultiplier=2\nDifficultyOffset=1\nDayCycleSpeedScale=1\n".into()); Dialog::ResetPage { index: 0, group: 0 } },
            &["Reset this page on The Island PvE?\nRemoves 3 lines from this page, so the game uses its own defaults. 2 of them have a value you changed.\n"], "Reset", |app, _| toasted(app, "settings use the game default again")),
        row("MessagePlayer", |app, _| {
            // The player is online when Send is pressed. No process exists in the fixture,
            // so the engine then reports that the run ended without opening a connection.
            running(app);
            let (id, name) = player();
            app.engine.live()[0].players.push(crate::logwatch::Player {
                id: id.clone(), name: name.clone(), profile: String::new(),
            });
            Dialog::MessagePlayer { index: 0, id, name, text: "hi".into() }
        },
            &["Message Rex\nhi\nSend\nCancel\n"], "Send", |app, _| toasted(app, "Could not reach the server: The server isn't running")),
        row("CopyToAll", |_, _| Dialog::CopyToAll { index: 0, what: "Scheduled messages", copy: |from, to| to.max_players = from.max_players + 5, targets: targets(), link: false },
            &["Copy scheduled messages to which servers?\nRagnarok Cluster\nThis replaces what those servers have now.\n"], "Copy", |app, _| { let config = app.engine.config(); config.servers[1].max_players == config.servers[0].max_players + 5 }),
        Row { back: "Close", ..row("Monitor", |_, _| Dialog::Monitor { index: 0, players: true },
            &["Connected players: The Island PvE\nUpdates every few seconds while the server runs.\nNobody is online.\nClose\n"], "Close", nothing) },
        row("ImportAdmins", |_, _| Dialog::ImportAdmins { index: 0, import: crate::ui::players::AdminImport { ids: vec![player().0], blank: 0, invalid: 0, duplicate: 1 } },
            &["Import this admin list?\nIt has 1 valid IDs, and The Island PvE has 0 admins now.\n", "Ignored lines: 1 duplicate.\nMerge\nReplace\nCancel\n"], "Merge", |app, _| app.engine.config().servers[0].admins == [player().0]),
        row("ConfirmAdmin", |_, _| Dialog::ConfirmAdmin { index: 0, id: player().0, name: player().1, admin: true },
            &["Make Rex an admin?\nThey get full control of the server in the game.\n"], "Make", |app, _| app.engine.config().servers[0].admins == [player().0]),
        // A SteamCMD that is there and a fresh answer, so nothing is fetched, and a cluster with nobody in it.
        row("UpdateAll", |app, dir| { let exe = dir.join("steamcmd.txt"); std::fs::write(&exe, "not a program").unwrap(); app.engine.config().steamcmd_path = exe.display().to_string(); *crate::engine::lock(&app.engine.latest_build) = Some((std::time::Instant::now(), Some("5".into()))); Dialog::UpdateAll { cluster: Some("nobody".into()), running: 3, one_first: None } },
            &["Update all servers?\nServers to restart: 3. They warn players for 15 minutes"], "Update all", |app, _| toasted(app, "No servers can be updated right now.")),
        row("Bulk", |app, _| { running(app); Dialog::Bulk { kind: crate::ui::home::Bulk::Restart, cluster: None } },
            &["Restart all servers?\n1 running server will restart."], "Restart 1 server", |app, _| app.engine.live()[0].state == State::Stopping),
        row("ImportFiles", |app, dir| { std::fs::create_dir_all(dir.join("from")).unwrap(); running(app); Dialog::ImportFiles { endpoint: app.engine.server(0).unwrap().endpoint, source: dir.join("from"), without_saves: true, problem: None, details:String::new(), fingerprint:[0;32] } },
            &["Copy files into The Island PvE?\n", "Keep this server’s worlds, map and cluster\nCopy worlds and use the source manager’s map and cluster\nCopy\n"], "Copy", |app, _| toasted(app, "Stop the server and wait for its backup to finish first")),
        row("CopySettings", |_, _| Dialog::CopySettings { from: 0, to: 1 },
            &["Replace the settings on Ragnarok Cluster?\nGame settings from The Island PvE replace everything on Ragnarok Cluster.\n"], "Copy settings", |app, _| toasted(app, "Settings copy failed: the source has neither")),
        row("CopyGameSettings", |_, _| Dialog::CopyGameSettings { index: 0, targets: targets() },
            &["Copy game settings to which servers?\nRagnarok Cluster\nThis replaces every game setting on the chosen servers with those from The Island PvE."], "Copy", |app, _| toasted(app, "Game settings weren't copied to Ragnarok Cluster. Notifications say why.")),
        row("CopyMods", |app, _| {
            let mut config = app.engine.config();
            config.servers[0].mods = vec![101, 102];
            config.servers[0].mod_names.insert(101, "Alpha Mod".into());
            let from = config.servers[0].endpoint.clone();
            let to = config.servers[1].endpoint.clone();
            drop(config);
            Dialog::copy_mods(1, to, Some(from))
        },
            &["Copy mods into Ragnarok Cluster\n", "2 mods to add\n", "Alpha Mod\n"], "Copy mods", |app, _| app.engine.config().servers[1].mods == [101, 102]),
        Row { back: "Close", closes: false, ..row("FindPlayer", |app, _| { let mut dialog = Dialog::find_player(0, &id_of(app, 0), "Rex"); if let Dialog::FindPlayer { search_now, .. } = &mut dialog { *search_now = false; } dialog },
            &["Find a player in backups\nSearch by name, player ID or tribe ID", "This doesn't check other maps or transfers.\n", "Rex\nSearch\nClose\n"], "Search", |app, _| matches!(&app.dialog, Some(Dialog::FindPlayer { found: Some(_), .. }))) },
        Row { closes: false, ..row("SettingsHistory", |_, dir| Dialog::SettingsHistory { items: vec![saved_copy(dir)], picked: Some(0), pending: None },
            &["Go back to earlier settings\nThis restores Hub and server settings", "keeps current permissions for web access, the Discord bot, tools and managed server administrators", "Sun 1 Nov 2026, 00:00, 2 servers, 9 B\n"], "Restore and reopen", |app, _| toasted(app, "Couldn't bring those settings back: that copy can't be read")) },
        row("ModWarning", |app, _| {
            let server = app.engine.server(0).unwrap();
            app.engine.seed_modded_ready_run(&server);
            let findings = app.engine.mod_launch_warnings(&server);
            let revision = app.engine.mod_review_revision(&server);
            Dialog::mod_warning(0, &server, findings, revision)
        },
            &["Review mods before starting The Island PvE\n", "All active mods disappeared", "Review mods", "Back up first", "Continue once"],
            "Continue once", |app, _| toasted(app, "isn't installed yet")),
        // It backs out to its own choices, and only those end it.
        Row { back: "Go back", closes: false, ..row("Recovery", |_, dir| Dialog::Recovery { problem: "It is damaged".into(), note: None, items: vec![saved_copy(dir)], picked: Some(0), pending: None, asking: Some(RecoveryChoice::Copy), cleaning: None },
            &["Your settings need attention\nIt is damaged\nNothing has been changed. Choose what to do next.\n", "This replaces your settings with the chosen copy", "resets permissions for web access, the Discord bot, tools and managed server administrators", "Yes, use this copy\nGo back\n"], "Yes, use this copy",
            |app, _| matches!(&app.dialog, Some(Dialog::Recovery { note: Some(note), .. }) if note.contains("Couldn't use that copy"))) },
    ]
}

/// The app and folder for one go at a row, with its question up and what it looks at off the window's thread in.
fn open(row: &Row) -> (egui::Context, App, OwnDir) {
    let (ctx, dir) = (egui::Context::default(), own_dir("every-pop-up"));
    let mut app = test_app(&ctx);
    app.screenshot = None;
    app.engine.use_test_settings_target(&dir.0.join("app").join("config.json"));
    for (n, server) in app.engine.config().servers.iter_mut().enumerate() {
        let folder = dir.0.join(n.to_string());
        std::fs::create_dir_all(&folder).unwrap();
        server.folder = folder.display().to_string();
    }
    let dialog = (row.ask)(&mut app, &dir.0);
    assert_eq!(kind(&dialog), row.kind);
    app.dialog = Some(dialog);
    until(&ctx, &mut app, |_, drawn| drawn.named(row.main).is_some_and(|button| !button.2));
    (ctx, app, dir)
}

/// Draws the pop-up until `there`, for what comes from another thread. False if it never was.
fn until(ctx: &egui::Context, app: &mut App, there: impl Fn(&App, &Drawn) -> bool) -> bool {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let drawn = dialog_frames(ctx, app);
        if there(app, &drawn) {
            return true;
        }
        if std::time::Instant::now() > end {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn ui246_the_table_has_every_pop_up_once() {
    // `kind` can't miss one, so each of its names has to be a row.
    let mut names: Vec<&str> = include_str!("variant_tests.rs")
        .lines()
        .filter_map(|line| line.trim().strip_prefix("Dialog::")?.split_once("=> \"")?.1.strip_suffix("\","))
        .collect();
    let mut rows: Vec<&str> = rows().iter().map(|row| row.kind).collect();
    assert_eq!(rows.len(), 53);
    rows.sort_unstable();
    names.sort_unstable();
    assert_eq!(rows, names);
}

#[test]
fn a_player_leaving_while_typing_disables_send_and_keeps_the_message() {
    let row = rows().into_iter().find(|row| row.kind == "MessagePlayer").unwrap();
    let (ctx, mut app, _dir) = open(&row);
    app.engine.live()[0].players.clear();
    let drawn = dialog_frames(&ctx, &mut app);
    assert!(drawn.named("Send").unwrap().2);
    assert!(drawn.text.contains("This player is offline"));
    assert!(matches!(&app.dialog, Some(Dialog::MessagePlayer { text, .. }) if text == "hi"));
}

#[test]
fn ui246_every_pop_up_says_what_it_asks() {
    for row in rows() {
        let (ctx, mut app, _dir) = open(&row);
        let drawn = dialog_frames(&ctx, &mut app);
        for said in row.says {
            assert!(drawn.text.contains(said), "{}: not said: {said:?} in {:?}", row.kind, drawn.text);
        }
        for button in [row.main, row.back] {
            assert!(
                drawn.named(button).is_some_and(|node| !node.2),
                "{}: no {button:?} to press",
                row.kind
            );
        }
    }
}

#[test]
fn ui246_backing_out_of_a_pop_up_does_nothing() {
    let escape = egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };
    for row in rows() {
        for by in [None, Some(row.back), Some("Close")] {
            let (ctx, mut app, dir) = open(&row);
            let config = serde_json::to_string(&*app.engine.config()).unwrap();
            if let Some(button) = by {
                click_named(&ctx, TALL, button, &mut |ui| app.show_dialog(ui.ctx()));
            } else {
                draw_headless(&ctx, TALL, vec![escape.clone()], &mut |ui| app.show_dialog(ui.ctx()));
            }
            // The recovery screen stays up, back at its own choices.
            let back = match &app.dialog {
                Some(Dialog::Recovery { asking, .. }) => asking.is_none(),
                open => open.is_none(),
            };
            assert!(back, "{} via {by:?}: still up", row.kind);
            assert!(
                row.main == row.back || !(row.done)(&app, &dir.0),
                "{} via {by:?}: it went ahead",
                row.kind
            );
            assert_eq!(
                serde_json::to_string(&*app.engine.config()).unwrap(),
                config,
                "{} via {by:?}",
                row.kind
            );
            assert!(crate::engine::lock(&app.engine.toasts).is_empty(), "{} via {by:?}", row.kind);
        }
    }
}

#[test]
fn ui246_each_pop_ups_main_button_does_its_own_work() {
    for row in rows() {
        let (ctx, mut app, dir) = open(&row);
        assert!(
            row.main == row.back || !(row.done)(&app, &dir.0),
            "{}: done before it was pressed",
            row.kind
        );
        // Its next screen's buttons are no second question.
        if row.kind == "Recovery" {
            click_named(&ctx, TALL, row.main, &mut |ui| app.show_dialog(ui.ctx()));
        } else {
            confirm_named(&ctx, &mut app, row.main);
        }
        let done = until(&ctx, &mut app, |app, _| {
            (row.done)(app, &dir.0) && app.dialog.is_none() == row.closes
        });
        assert!(
            done,
            "{}: pressed, done {}, up {}: {:?}",
            row.kind,
            (row.done)(&app, &dir.0),
            app.dialog.is_some(),
            (
                dialog_frames(&ctx, &mut app).text,
                crate::engine::lock(&app.engine.toasts)
                    .iter()
                    .map(|t| t.text.clone())
                    .collect::<Vec<_>>()
            )
        );
        // Nothing is left counting down.
        app.engine.cancel_countdowns();
    }
}
