use std::sync::mpsc;

use super::*;
use crate::remote_host::{Command, Conn, HostRef, RemoteServer, SavedHost};

pub(in crate::ui) fn saved() -> HostRef {
    HostRef::Saved(SavedHost::new("Box", "https://192.0.2.1:8443", "operator-key-fixture").expect("the OS seals the key"))
}

pub(in crate::ui) const OPERATIONS: &[&str] = &[
    "profiles",
    "profileEdit",
    "start",
    "stop",
    "restart",
    "update",
    "kill",
    "rcon",
    "backups",
    "backupCreate",
    "backupRestore",
    "playerKick",
    "playerBan",
    "playerUnban",
    "players",
    "logs",
    "wipe",
    "bulkStopAll",
    "bulkRestartAll",
    "bulkUpdateAll",
];

#[test]
fn a_slow_console_refresh_does_not_queue_duplicates_and_shows_partial_or_failed_reads() {
    let (mut app, commands) = live_host(OPERATIONS, json!({}));
    app.view = View::Server(0);
    app.page = Page::Console;
    app.client_reads();
    assert_eq!(sent(&commands).len(), 2);
    let link = app.client.as_mut().unwrap();
    let shared = link.session.view.clone();
    for at in link.asked.values_mut() {
        *at -= READ_AGAIN;
    }
    app.client_reads();
    assert!(sent(&commands).is_empty());
    let fetched = |result| remote_host::Fetched {
        at: Instant::now(),
        result,
    };
    lock(&shared).reads.insert(
        "players:one".into(),
        fetched(Ok(json!({"partial": true, "players": [{"id": "abc", "name": "Amy"}]}))),
    );
    lock(&shared).reads.insert("log:one".into(), fetched(Err("Log unavailable".into())));
    app.client_reads();
    assert_eq!(sent(&commands).len(), 2);
    assert_eq!(app.engine.live()[0].players[0].name, "Amy");
    let ctx = egui::Context::default();
    crate::ui::theme::apply(&ctx);
    let strip = |app: &mut App| {
        crate::ui::tests::draw_headless(&ctx, egui::vec2(1200.0, 600.0), vec![], &mut |ui| app.client_strip(ui, Some(0))).text
    };
    let text = strip(&mut app);
    assert!(
        text.contains("incomplete player list") && text.contains("Log unavailable"),
        "{text}"
    );
    lock(&shared)
        .reads
        .insert("players:one".into(), fetched(Err("Roster unavailable".into())));
    app.client_reads();
    assert_eq!(app.engine.live()[0].players[0].name, "Amy");
    assert!(strip(&mut app).contains("Roster unavailable"));
}

#[test]
fn unanswered_commands_keep_their_lookup_and_notify_once_when_resolved() {
    let (mut app, _commands) = live_host(&[], json!({}));
    let shared = app.client.as_ref().unwrap().session.view.clone();
    {
        let mut view = lock(&shared);
        for i in 0..5 {
            let mut command = remote_host::CommandRecord::accepted_for_test("one", "start", "job");
            command.request_id = format!("request-{i}");
            view.commands.push(command);
        }
        view.commands[0].outcome = Outcome::Unknown;
        assert_eq!(visible_outcomes(&view, "one", 3).count(), 4);
        assert_eq!(visible_outcomes(&view, "two", 3).count(), 0);
    }
    app.client_toasts();
    assert!(!app.client.as_ref().unwrap().told["request-0"]);
    lock(&shared).commands[0].outcome = Outcome::Failed("Host refused".into());
    app.client_toasts();
    app.client_toasts();
    assert!(app.client.as_ref().unwrap().told["request-0"]);
    assert_eq!(visible_outcomes(&lock(&shared), "one", 3).count(), 3);
    assert_eq!(
        crate::engine::lock(&app.engine.toasts)
            .iter()
            .filter(|t| t.text.contains("Host refused"))
            .count(),
        1
    );
}

/// A live host with two servers, the first with its settings read.
pub(in crate::ui) fn live_host(operations: &[&str], features: Value) -> (App, mpsc::Receiver<Command>) {
    let (session, commands) = Session::detached(saved());
    {
        let mut view = lock(&session.view);
        view.host_id = Some("stub-host".into());
        view.os = "linux".into();
        view.machine.conn = Conn::Live;
        view.machine.last_ok = Some(Instant::now());
        view.operations = operations
            .iter()
            .map(|op| (op.to_string(), json!(1)))
            .collect::<serde_json::Map<_, _>>()
            .into();
        view.features = features;
        view.servers = vec![
            RemoteServer {
                id: "one".into(),
                name: "The Island".into(),
                map: "TheIsland_WP".into(),
                state: "running".into(),
                players: 2,
            },
            RemoteServer {
                id: "two".into(),
                name: "Ragnarok".into(),
                map: "Ragnarok_WP".into(),
                state: "stopped".into(),
                players: 0,
            },
        ];
        view.settings.insert(
            "one".into(),
            json!({"settings": {
                    "identity_and_network": {"session_name": "Island PvE", "port": 7777, "max_players": 40, "folder": "/srv/ark/island"},
                    "launch_and_map": {"cpu_mask": 0, "battleye": false},
                    "passwords": {"rcon_password": "set"}},
                "revisions": {"identity_and_network": "r1", "launch_and_map": "l1", "passwords": "p1"}}),
        );
        view.generation = 1;
    }
    (App::for_host(session), commands)
}

pub(in crate::ui) fn sent(commands: &mpsc::Receiver<Command>) -> Vec<Command> {
    commands.try_iter().collect()
}

#[test]
fn host_tabs_stay_available_and_write_only_secrets_are_not_reported_missing() {
    use crate::ui::{app_settings, tests::draw_headless, View};
    let (mut app, _commands) = live_host(&[], json!({}));
    let ctx = egui::Context::default();
    crate::ui::theme::apply(&ctx);
    app.view = View::AppSettings;
    let draw = |app: &mut App| {
        let mut frame = || draw_headless(&ctx, egui::vec2(1100.0, 1700.0), vec![], &mut |ui| app.draw_client(ui, &ctx));
        frame();
        frame()
    };
    let unavailable = draw(&mut app);
    assert!(unavailable.named("Help").is_some(), "{}", unavailable.text);
    app.tab = app_settings::HELP_TAB;
    let help = draw(&mut app);
    assert!(
        help.text.contains("Find a task") && !help.text.contains("can't be read from here"),
        "{}",
        help.text
    );
    {
        let mut view = lock(&app.client.as_ref().unwrap().session.view);
        view.operations = json!({"appSettings": 1});
        view.finish_app_load(Ok(json!({
            "settings": {"app": {"web_enabled":true, "web_lan":true, "global_messages_enabled":true, "global_messages":[],
                "hooks":[{"name":"Team","url":"set","at":0,"tag":"v1"}]},
                "passwords":{"web_password":"set"}},
            "revisions":{"app":"r1","passwords":"p1"}
        })));
        view.settings.get_mut("one").unwrap()["settings"]["passwords"]["webhook_url"] = json!("set");
    }
    app.tab = app_settings::WEB_TAB;
    let web = draw(&mut app);
    assert!(web.named("Turn on the web page").unwrap().2);
    assert!(
        web.text.contains("Password saved on the host") && !web.text.contains("password needs at least"),
        "{}",
        web.text
    );
    app.open_server(0);
    app.open_page(Page::Messages);
    let messages = draw(&mut app);
    assert!(messages.named("Send these on all servers instead of each server's own").unwrap().2);
    assert!(!messages.named("Pause messages on this server").unwrap().2);
    app.open_page(Page::Alerts);
    let alerts = draw(&mut app);
    assert!(alerts.text.contains("Webhook saved on the host"), "{}", alerts.text);
    assert!(lock(&app.client.as_ref().unwrap().session.view).drafts.is_empty());
}

#[test]
fn a_remote_webhook_test_waits_for_the_destination_to_be_saved() {
    use crate::remote_host::APP_SETTINGS;
    let (mut app, _commands) = live_host(&["appSettings", "appSettingsEdit", "linkTest"], json!({}));
    lock(&app.client.as_ref().unwrap().session.view).finish_app_load(Ok(json!({
        "settings":{"app":{"hooks":[{"name":"Team","url":"set","at":0,"tag":"v1"}]}},
        "revisions":{"app":"r1"}
    })));
    let ctx = egui::Context::default();
    crate::ui::theme::apply(&ctx);
    app.view = crate::ui::View::AppSettings;
    app.tab = 3;
    let draw =
        |app: &mut App| crate::ui::tests::draw_headless(&ctx, egui::vec2(1100.0, 1200.0), vec![], &mut |ui| app.draw_client(ui, &ctx));
    draw(&mut app);
    let saved = draw(&mut app);
    assert!(!saved.named("Test").unwrap().2);
    assert!(saved.named("Use for unset alerts").unwrap().2);
    let size = egui::vec2(1100.0, 1200.0);
    crate::ui::tests::click_named(&ctx, size, "Webhook link for Team", &mut |ui| app.draw_client(ui, &ctx));
    let replacement = "https://example.invalid/changed";
    crate::ui::tests::draw_headless(&ctx, size, vec![egui::Event::Paste(replacement.into())], &mut |ui| {
        app.draw_client(ui, &ctx)
    });
    assert_eq!(app.engine.config().hooks[0].url, replacement);
    assert!(draw(&mut app).named("Test").unwrap().2);
    assert!(lock(&app.client.as_ref().unwrap().session.view)
        .draft(APP_SETTINGS, "app", "hooks")
        .is_some());
}

#[test]
fn a_hosts_profiles_fill_the_shared_screens_and_nothing_of_this_pc() {
    let (app, _commands) = live_host(OPERATIONS, json!({}));
    assert_eq!(mirror_ids(&app), ["one", "two"]);
    let config = app.engine.config();
    let island = &config.servers[0];
    assert_eq!((island.name.as_str(), island.map.as_str()), ("The Island", "TheIsland_WP"));
    assert_eq!(
        (island.session_name.as_str(), island.port, island.max_players),
        ("Island PvE", 7777, 40)
    );
    assert_eq!(island.folder, "/srv/ark/island", "the host's own path, shown as text");
    assert!(island.rcon_password.is_empty(), "passwords are write-only and never read back");
    drop(config);
    let states: Vec<State> = app.engine.live().iter().map(|l| l.state).collect();
    assert_eq!(states, [State::Running, State::Stopped]);
    // The engine that holds the copy acts on nothing of this PC, whatever asks it to.
    assert!(app.engine.refuse_on_client_copy().is_err());
    assert!(app
        .engine
        .start_outcome(1, None)
        .is_err_and(|why| why.contains("only shows another Hub")));
    assert!(app.engine.update_as(1, None, false, None).is_err());
    assert!(app.engine.backup_as(1, None, crate::engine::BackupKind::Manual).is_err());
}

#[test]
fn an_edit_on_a_hosts_screen_becomes_a_draft_and_typing_it_back_drops_it() {
    let (mut app, commands) = live_host(OPERATIONS, json!({}));
    app.edit(0, |s| {
        s.session_name = "Mine".into();
        true
    });
    {
        let view = lock(&app.client.as_ref().unwrap().session.view);
        let draft = view.draft("one", "identity_and_network", "session_name").expect("drafted");
        assert_eq!(
            (&draft.base, &draft.value, draft.base_revision.as_str()),
            (&json!("Island PvE"), &json!("Mine"), "r1")
        );
        assert_eq!(view.drafts.len(), 1, "only the changed field");
    }
    assert!(
        sent(&commands).iter().any(|c| matches!(c, Command::PersistDrafts)),
        "kept on disk as it is typed"
    );
    // Nothing is saved by itself: the person saves.
    assert!(!sent(&commands).iter().any(|c| matches!(c, Command::Save(_))));
    app.edit(0, |s| {
        s.session_name = "Island PvE".into();
        true
    });
    assert!(lock(&app.client.as_ref().unwrap().session.view).drafts.is_empty());
    // A password typed on a host's screen is drafted for the passwords group without any base.
    app.edit(0, |s| {
        s.rcon_password = "new-secret".into();
        true
    });
    let view = lock(&app.client.as_ref().unwrap().session.view);
    let draft = view.draft("one", "passwords", "rcon_password").expect("drafted");
    assert_eq!((&draft.base, &draft.value), (&Value::Null, &json!("new-secret")));
}

#[test]
fn a_field_the_host_does_not_support_keeps_its_value_and_is_never_sent() {
    let (mut app, _commands) = live_host(OPERATIONS, json!({"cpuPinning": false, "firewallMethod": "none"}));
    app.edit(0, |s| {
        s.cpu_mask = 3;
        true
    });
    assert!(lock(&app.client.as_ref().unwrap().session.view).drafts.is_empty());
    app.sync_mirror();
    assert_eq!(app.engine.config().servers[0].cpu_mask, 0, "the stored value is back");
    let told: Vec<String> = crate::engine::lock(&app.engine.toasts).iter().map(|t| t.text.clone()).collect();
    assert!(told.iter().any(|t| t.contains("doesn't support CPU pinning")), "{told:?}");
}

#[test]
fn actions_on_a_hosts_screen_go_to_the_host_or_say_it_does_not_support_them() {
    let (mut app, commands) = live_host(OPERATIONS, json!({}));
    assert!(app.client_act(Some(1), Act::Start));
    assert!(app.client_act(Some(0), Act::Restart { minutes: 7 }));
    assert!(app.client_act(Some(0), Act::Rcon("ListPlayers".into())));
    let calls: Vec<Call> = sent(&commands)
        .into_iter()
        .filter_map(|c| match c {
            Command::Call(call) => Some(call),
            _ => None,
        })
        .collect();
    let lines: Vec<(&str, &str, Value)> = calls.iter().map(|c| (c.operation, c.path.as_str(), c.body.clone())).collect();
    assert_eq!(
        lines,
        [
            ("start", "/api/host/1/profiles/two/start", json!({})),
            ("restart", "/api/host/1/profiles/one/restart", json!({"minutes": 7})),
            ("rcon", "/api/host/1/profiles/one/rcon", json!({"command": "ListPlayers"})),
        ]
    );
    assert!(
        calls[0].label.ends_with("on Box"),
        "every outcome names the host: {}",
        calls[0].label
    );
    // A destructive one asks the host what it would do first, and nothing is done until that is confirmed.
    assert!(app.client_act(Some(0), Act::Kill));
    let preview: Vec<Command> = sent(&commands);
    assert!(matches!(&preview[..], [Command::Preview { operation: "kill", path, .. }] if path == "/api/host/1/profiles/one/kill/preview"));
    assert!(app.client.as_ref().unwrap().plan.is_some());

    // A host that doesn't offer an operation is never sent it.
    let (mut app, commands) = live_host(&["profiles"], json!({}));
    assert_eq!(
        app.client_refusal(&Act::Start).as_deref(),
        Some("Not supported by this host (Box).")
    );
    assert!(app.client_act(Some(1), Act::Start), "handled, so the caller does nothing here");
    assert!(sent(&commands).is_empty());
    let told: Vec<String> = crate::engine::lock(&app.engine.toasts).iter().map(|t| t.text.clone()).collect();
    assert!(told.iter().any(|t| t.contains("Not supported by this host")), "{told:?}");
}

#[test]
fn while_the_host_is_not_live_nothing_is_sent_and_the_reason_says_why() {
    let (mut app, commands) = live_host(OPERATIONS, json!({}));
    lock(&app.client.as_ref().unwrap().session.view).machine.conn = Conn::Reconnecting {
        next_try: Instant::now() + Duration::from_secs(30),
        why: "no answer".into(),
    };
    let why = app.client_refusal(&Act::Start).expect("refused");
    assert!(why.starts_with("Not available. Host state: Reconnecting"), "{why}");
    assert!(app.client_act(Some(1), Act::Start));
    assert!(sent(&commands).is_empty());
}

#[test]
fn this_pcs_own_screens_are_never_routed() {
    let ctx = egui::Context::default();
    let mut app = crate::ui::tests::test_app(&ctx);
    assert!(!app.on_client());
    assert!(!app.client_act(Some(0), Act::Start), "the caller does it itself, as before");
    assert_eq!(app.client_refusal(&Act::Kill), None);
    assert_eq!(app.client_page_refusal(0), None);
}

/// Every call that acts on servers or files from the shared screens either goes through the host routing next to
/// it, or sits where a host's screens never reach. A new one fails here until it is one or the other.
#[test]
fn on_a_hosts_screens_every_action_goes_to_the_host_or_is_unreachable() {
    const ACTIONS: &[&str] = &[
        "start_in_background",
        "start_all",
        "start_all_known",
        "update",
        "save_world",
        "send_command",
        "cancel_countdown",
        "cancel_countdowns",
        "cancel_job",
        "cancel_waiting",
        "cancel_queue",
        "cancel_queued",
        "cancel_restarts",
        "backup_now",
        "set_banned",
        "set_banned_on_all",
        "change_whitelist",
        "run_busy",
        "run_busy_as",
        "apply_cpu",
        "refresh_dynamic",
        "switch_to_public",
        "set_folder_later",
        "wipe",
        "start_restore",
        "start_restore_task",
        "start_undo_restore",
        "kill_by_user",
        "kill_all",
        "kill_cluster",
        "kill_unreachable",
        "stop_by_user",
        "stop_all",
        "restart_all",
        "update_all",
        "update_stopped",
        "apply_check_fix",
        "change_servers",
        "remove_server",
        "delete_server",
        "add_server",
        "clean_mods",
        "reset_mods",
        "remove_all_mods",
        "import_files",
        "import_mod_files",
        "move_install_by_endpoint",
        "copy_server_by_endpoint",
        "copy_settings_between",
        "copy_mods_between",
        "rollback",
        "delete_cache",
        "validate_cache",
        "setup_steamcmd",
        "start_manager_import",
        "start_install_import",
        "install_api",
        "remove_api",
        "stage_ini",
        "flush_ini_edits",
        "flush_ini_in_turn",
        "copy_player_lists",
        "end_auto_start_pause",
        "end_auto_start_pauses",
        "auto_update_switched_off",
        "remove_profile_by_endpoint",
        "complete_install_deletion",
        "prepare_install_deletion",
        "start_install_deletion_preparation",
        "clear_wild_dinos_as",
    ];
    // Files a host's screens never draw: each is replaced by a notice or never opened there.
    const UNREACHABLE_FILES: &[(&str, &str)] = &[
        ("dialogs.rs", "client_dialog answers or replaces every dialog on a host's screens"),
        ("restore.rs", "a dialog, replaced on a host's screens"),
        ("wizard.rs", "the wizard never opens on a host's screens"),
    ];
    // Calls in files a host's screens do draw, in code they don't reach, with where it is cut off.
    const UNREACHABLE_CALLS: &[(&str, &str, &str)] = &[
        ("backups.rs", "backup_now", "backups_page returns to client_backups first"),
        (
            "backups.rs",
            "run_busy",
            "the player and settings backup tabs are not shown for a host",
        ),
        (
            "backups.rs",
            "run_busy_as",
            "move_backups runs past backups_page's return for a host; a folder change is refused first",
        ),
        ("home.rs", "change_servers", "the SwitchAll dialog is replaced"),
        ("home.rs", "end_auto_start_pauses", "the SwitchAll dialog is replaced"),
        ("home.rs", "cancel_countdowns", "more_menu returns first on a host's screens"),
        ("home.rs", "cancel_queued", "more_menu returns first on a host's screens"),
        ("home.rs", "cancel_restarts", "more_menu returns first on a host's screens"),
        ("home.rs", "restart_all", "the Bulk dialog is answered by client_dialog"),
        ("home.rs", "apply_check_fix", "the Bulk dialog is answered by client_dialog"),
        ("home.rs", "update_stopped", "the Bulk dialog is answered by client_dialog"),
        ("home.rs", "update_all", "ask_update_all sends Act::UpdateAll first"),
        (
            "launch_options.rs",
            "install_api",
            "server_api_page hands a host's page to client_server_api first",
        ),
        ("app_settings.rs", "validate_cache", "tools_tab returns first on a host's screens"),
        (
            "app_settings.rs",
            "start_manager_import",
            "finish_import_picks runs only on this PC's own screens; a host's Import tab opens client_import_tab",
        ),
        ("menus.rs", "copy_player_lists", "the CopyList dialog is replaced"),
        ("menus.rs", "update", "server_menu hands a host's menu to client_server_menu"),
        ("menus.rs", "save_world", "server_menu hands a host's menu to client_server_menu"),
        (
            "menus.rs",
            "cancel_countdown",
            "server_menu hands a host's menu to client_server_menu",
        ),
        ("menus.rs", "cancel_job", "server_menu hands a host's menu to client_server_menu"),
        ("menus.rs", "backup_now", "server_menu hands a host's menu to client_server_menu"),
        (
            "menus.rs",
            "end_auto_start_pause",
            "server_menu hands a host's menu to client_server_menu",
        ),
        (
            "menus.rs",
            "auto_update_switched_off",
            "server_menu hands a host's menu to client_server_menu",
        ),
        ("menus.rs", "validate_cache", "tools_menu returns first on a host's screens"),
        (
            "overview.rs",
            "set_folder_later",
            "a host's folder is shown as text and finish_folder_draft returns first",
        ),
        (
            "players.rs",
            "change_whitelist",
            "save_whitelist hands a host's change to client_whitelist first",
        ),
        (
            "players.rs",
            "set_banned_on_all",
            "ban_everywhere is drawn only by this PC's ban question; pages.rs asks a host's",
        ),
        (
            "players.rs",
            "set_banned",
            "ban and unban come from dialogs pages.rs answers on a host's screens",
        ),
        (
            "game_settings.rs",
            "run_busy",
            "the Copy and import and Advanced tabs are not shown for a host",
        ),
        ("game_settings.rs", "stage_ini", "stage_settings returns first on a host's screens"),
        (
            "compare.rs",
            "flush_ini_edits",
            "apply refuses client copies before flushing any local edits",
        ),
        (
            "game_settings.rs",
            "flush_ini_in_turn",
            "flush_settings and save_replacement return first on a host's screens",
        ),
        (
            "game_settings.rs",
            "flush_ini_edits",
            "flush_settings_within returns first on a host's screens",
        ),
    ];
    const GUARDS: &[&str] = &["client_act", "client_send", "on_client", "client_start_all"];
    let folder = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src").join("ui");
    let mut unexplained = Vec::new();
    for (path, code) in crate::findings_guard::shipped_files(&folder, true) {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if name == "client.rs" || UNREACHABLE_FILES.iter().any(|(file, _)| *file == name) {
            continue;
        }
        let lines: Vec<&str> = code.lines().collect();
        for (at, line) in lines.iter().enumerate() {
            // A call split after `engine` reads as one line.
            let joined = if line.trim_end().ends_with("engine") {
                format!("{}{}", line.trim_end(), lines.get(at + 1).map_or("", |next| next.trim_start()))
            } else {
                (*line).to_owned()
            };
            for action in ACTIONS {
                if !joined.contains(&format!("engine.{action}(")) {
                    continue;
                }
                let near = lines[at.saturating_sub(4)..=at].join("\n");
                if GUARDS.iter().any(|guard| near.contains(guard)) {
                    continue;
                }
                if UNREACHABLE_CALLS.iter().any(|(file, call, _)| *file == name && call == action) {
                    continue;
                }
                unexplained.push(format!("{name}:{} engine.{action}", at + 1));
            }
        }
    }
    assert!(
        unexplained.is_empty(),
        "route these through client_act, or say why a host's screens never reach them: {unexplained:#?}"
    );
}

#[test]
fn a_server_whose_settings_are_not_in_yet_shows_no_defaults_as_the_hosts() {
    let (mut app, _commands) = live_host(OPERATIONS, json!({}));
    assert_eq!(app.client_page_refusal(0), None);
    assert_eq!(app.client_page_refusal(1), Some("Reading this server's settings from the host."));
    // Nor is an edit there taken for one, as there is nothing to compare it with yet.
    app.edit(1, |s| {
        s.max_players = 12;
        true
    });
    assert!(lock(&app.client.as_ref().unwrap().session.view).drafts.is_empty());
    app.page = Page::GameSettings;
    assert!(app
        .client_page_refusal(0)
        .is_some_and(|why| why.starts_with("Not supported by this host")));
    app.engine.config().lock_while_running = true;
    let ctx = egui::Context::default();
    let drawn = crate::ui::tests::draw_headless(&ctx, crate::ui::tests::TALL, vec![], &mut |ui| app.draw_page(ui, 0));
    assert!(drawn.text.contains("Not supported by this host"));
    assert!(!drawn.text.contains("Unlock"));
    // The Server API page asks the host about its own install.
    app.page = Page::ServerApi;
    assert_eq!(app.client_page_refusal(0), None);
}

#[test]
fn every_question_about_a_host_names_it_on_its_button() {
    fn texts(shape: &egui::epaint::Shape, into: &mut Vec<String>) {
        match shape {
            egui::epaint::Shape::Text(text) => into.push(text.galley.text().to_owned()),
            egui::epaint::Shape::Vec(shapes) => shapes.iter().for_each(|shape| texts(shape, into)),
            _ => {}
        }
    }
    let (mut app, commands) = live_host(OPERATIONS, json!({}));
    let ctx = egui::Context::default();
    app.dialog = Some(dialogs::Dialog::Kill(0));
    let mut shown = Vec::new();
    for _ in 0..2 {
        shown.clear();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| app.client_dialog(ui.ctx()));
        output.textures_delta.clear();
        output.shapes.iter().for_each(|clipped| texts(&clipped.shape, &mut shown));
    }
    // The question stays until it is answered, nothing is sent meanwhile, and its button names the host.
    assert!(matches!(app.dialog, Some(dialogs::Dialog::Kill(0))));
    assert!(sent(&commands).is_empty());
    assert!(shown.iter().any(|t| t == "Force stop The Island on Box?"), "{shown:?}");
    assert!(shown.iter().any(|t| t == "Force stop on Box"), "{shown:?}");
    // A question this PC's screens would answer with this PC's files is not asked for a host.
    app.dialog = Some(dialogs::Dialog::DeleteCache);
    for _ in 0..2 {
        shown.clear();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| app.client_dialog(ui.ctx()));
        output.textures_delta.clear();
        output.shapes.iter().for_each(|clipped| texts(&clipped.shape, &mut shown));
    }
    assert!(
        shown.iter().any(|t| t.starts_with("Not supported by this host from this window")),
        "{shown:?}"
    );
    assert!(sent(&commands).is_empty());
}

#[test]
fn a_hosts_preview_names_what_it_would_end_whatever_its_shape() {
    // Force stop: one server.
    let kill = json!({"profileId": "one", "name": "The Island", "state": "running", "playersOnline": 3});
    assert_eq!(plan_lines(&kill), ["The Island, running, 3 players online"]);
    // Stop all: the servers it stops and those it leaves.
    let bulk = json!({"targets": [{"profileId": "one", "name": "The Island", "playersOnline": 0}], "skipped": [{"profileId": "two"}]});
    assert_eq!(plan_lines(&bulk), ["The Island, 0 players online", "Left as they are: 1 server"]);
    // Wipe: what it deletes.
    let wipe = json!({"wipeableFiles": 4, "deleteFiles": ["a.ark", "b.arkprofile"]});
    assert_eq!(plan_lines(&wipe), ["Delete files: 2 items", "Wipeable files: 4"]);
    // Nothing readable: nothing is offered to execute.
    assert!(plan_lines(&json!(null)).is_empty());
}

#[test]
fn a_cluster_question_on_a_hosts_screen_reaches_only_that_cluster() {
    let (mut app, commands) = live_host(OPERATIONS, json!({}));
    assert!(app.client_act(
        None,
        Act::StopAll {
            minutes: 3,
            cluster: Some("c1".into())
        }
    ));
    assert!(app.client_act(None, Act::UpdateAll { cluster: None }));
    let previews: Vec<(String, Value)> = sent(&commands)
        .into_iter()
        .filter_map(|c| match c {
            Command::Preview { path, body, .. } => Some((path, body)),
            _ => None,
        })
        .collect();
    assert_eq!(
        previews,
        [
            (
                "/api/host/1/bulk/stop-all/preview".to_owned(),
                json!({"minutes": 3, "cluster": "c1"})
            ),
            ("/api/host/1/bulk/update-all/preview".to_owned(), json!({})),
        ]
    );
}

#[test]
fn the_open_page_follows_its_server_when_the_hosts_list_changes_order() {
    let (mut app, _commands) = live_host(OPERATIONS, json!({}));
    assert_eq!(app.remote_online(0), Some(2));
    app.engine.live()[0].players.push(crate::logwatch::Player {
        name: "Island player".into(),
        id: "p1".into(),
        profile: String::new(),
    });
    app.view = View::Server(1);
    {
        let mut view = lock(&app.client.as_ref().unwrap().session.view);
        view.servers.reverse();
        view.generation += 1;
    }
    app.sync_mirror();
    assert!(matches!(app.view, View::Server(0)), "Ragnarok is first now");
    assert_eq!(app.remote_online(0), Some(0));
    assert_eq!(app.remote_online(1), Some(2));
    assert!(app.engine.live()[0].players.is_empty());
    lock(&app.client.as_ref().unwrap().session.view).servers.retain(|s| s.id != "two");
    lock(&app.client.as_ref().unwrap().session.view).generation += 1;
    app.sync_mirror();
    assert!(matches!(app.view, View::Home), "its server is gone from the host");
}

#[test]
fn illustrations_distinguish_a_live_empty_host_from_reconnecting() {
    use crate::ui::illustrations::{finish_frame, Art};
    let (mut app, _commands) = live_host(OPERATIONS, json!({}));
    let ctx = egui::Context::default();
    let view = app.client.as_ref().unwrap().session.view.clone();
    {
        let mut view = lock(&view);
        view.servers.clear();
        view.generation += 1;
    }
    let draw = |app: &mut App| {
        crate::ui::tests::draw_headless(&ctx, Vec2::new(1280.0, 800.0), vec![], &mut |ui| {
            app.draw_client(ui, &ctx);
            finish_frame(&ctx);
        })
    };
    let live = draw(&mut app);
    assert!(live.text.contains("Add a server on this host"));
    assert!(Art::RemoteHost.cached(&ctx).is_some());
    assert!(Art::FirstServer.cached(&ctx).is_none());
    lock(&view).machine.conn = Conn::Connecting;
    let connecting = draw(&mut app);
    assert!(connecting.text.contains("Connecting to Box…"));
    assert!(!connecting.text.contains("Add a server on this host"));
    assert!(Art::RemoteHost.cached(&ctx).is_none());
    lock(&view).machine.conn = Conn::Reconnecting {
        next_try: Instant::now() + Duration::from_secs(30),
        why: "no answer".into(),
    };
    assert!(draw(&mut app).text.contains("Reconnecting to Box…"));
    assert!(Art::RemoteHost.cached(&ctx).is_none());
    if let Some(local) = crate::remote_host::this_pc() {
        app.client.as_mut().unwrap().session.host = local;
        lock(&view).machine.conn = Conn::Live;
        assert!(draw(&mut app).text.contains("Add your first server"));
        assert!(Art::FirstServer.cached(&ctx).is_some());
    }
}

#[test]
fn two_hosts_screens_never_share_an_id() {
    // The accesskit node of each widget named `name`, by the id egui gave it.
    fn ids_of(ctx: &egui::Context, app: &mut App, name: &str) -> std::collections::HashSet<egui::accesskit::NodeId> {
        let mut found = std::collections::HashSet::new();
        for _ in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let ctx = ui.ctx().clone();
                app.draw_client(ui, &ctx);
            });
            output.textures_delta.clear();
            found = output
                .platform_output
                .accesskit_update
                .map(|update| {
                    update
                        .nodes
                        .into_iter()
                        .filter(|(_, node)| node.label().or(node.value()) == Some(name))
                        .map(|(id, _)| id)
                        .collect()
                })
                .unwrap_or_default();
        }
        found
    }
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let (mut first, _a) = live_host(OPERATIONS, json!({}));
    let (mut second, _b) = live_host(OPERATIONS, json!({}));
    lock(&second.client.as_ref().unwrap().session.view).host_id = Some("another-host".into());
    for app in [&mut first, &mut second] {
        app.open_server(0);
    }
    let one = ids_of(&ctx, &mut first, "Overview");
    let two = ids_of(&ctx, &mut second, "Overview");
    assert!(!one.is_empty() && !two.is_empty(), "{one:?} {two:?}");
    assert!(one.is_disjoint(&two), "the same ids on two hosts' screens: {one:?}");
    // A question's id is salted too.
    assert_ne!(
        {
            set_screen_salt(Some(first.client.as_ref().unwrap().salt()));
            screen_id("host-plan")
        },
        {
            set_screen_salt(Some(second.client.as_ref().unwrap().salt()));
            screen_id("host-plan")
        }
    );
    set_screen_salt(None);
    assert_eq!(
        screen_id("host-plan"),
        egui::Id::unique("host-plan"),
        "this PC's own ids are unchanged"
    );
}

#[test]
fn unsaved_game_data_rows_on_a_hosts_screen_hold_the_close() {
    let (mut app, _commands) = live_host(OPERATIONS, json!({}));
    assert!(app.client_close_blockers().is_empty());
    app.settings.loaded_for = Some(0);
    app.settings.draft_for_test();
    let lines = app.client_close_blockers();
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("Unsaved rows on the Game data or Raw files tab of The Island.")),
        "{lines:?}"
    );
}

/// The paths `commands` sent, previews and calls alike.
fn paths(commands: &mpsc::Receiver<Command>) -> Vec<String> {
    sent(commands)
        .into_iter()
        .filter_map(|command| match command {
            Command::Call(call) => Some(call.path),
            Command::Preview { path, .. } => Some(path),
            _ => None,
        })
        .collect()
}

#[test]
fn remote_start_all_skips_queued_and_excluded_profiles() {
    let (mut app, commands) = live_host(OPERATIONS, json!({}));
    app.engine.live()[0].state = State::Stopped;
    let session = &app.client.as_ref().unwrap().session;
    lock(&session.view).settings.get_mut("one").unwrap()["settings"]["schedule"] = json!({"skip_multi": true});
    assert!(app.client_start_all(None));
    assert!(paths(&commands).is_empty(), "one excluded on host, two still loading");
    {
        let mut view = lock(&app.client.as_ref().unwrap().session.view);
        view.settings.get_mut("one").unwrap()["settings"]["schedule"]["skip_multi"] = json!(false);
        view.settings
            .insert("two".into(), json!({"settings":{"schedule":{"skip_multi":false}}}));
    }
    app.engine.config().servers[0].skip_multi = true;
    lock(&app.client.as_ref().unwrap().session.view).waiting.insert(
        "two".into(),
        crate::engine::Waiting {
            action: "start".into(),
            start_position: Some(1),
        },
    );
    assert!(app.client_start_all(None));
    assert!(paths(&commands).is_empty());
    app.engine.config().servers[0].skip_multi = false;
    assert!(app.client_start_all(None));
    assert_eq!(paths(&commands), ["/api/host/1/profiles/one/start"]);
}

#[test]
fn queued_work_updates_and_every_countdown_are_called_off_on_the_host() {
    let mut operations = OPERATIONS.to_vec();
    operations.extend(["cancelQueued", "cancelQueue", "cancelUpdate", "bulkKillAll"]);
    let (mut app, commands) = live_host(&operations, json!({}));
    lock(&app.client.as_ref().unwrap().session.view).waiting.insert(
        "one".into(),
        crate::engine::Waiting {
            action: "restart".into(),
            start_position: Some(1),
        },
    );
    assert_eq!(app.client_waiting(0).as_deref(), Some("restart"));
    assert_eq!(app.client_waiting_count(), 1);
    app.client_cancel_waiting(0);
    app.client_cancel_update(1);
    app.client_cancel_countdowns();
    assert_eq!(
        paths(&commands),
        [
            "/api/host/1/profiles/one/queue/cancel",
            "/api/host/1/profiles/two/update/cancel",
            "/api/host/1/queue/cancel"
        ]
    );
    // Force stop all is previewed by the host, which names what it ends.
    let ctx = egui::Context::default();
    app.dialog = Some(dialogs::Dialog::KillAll);
    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| app.client_dialog(ui.ctx()));
    output.textures_delta.clear();
    assert_eq!(paths(&commands), ["/api/host/1/bulk/kill-all/preview"]);
}

#[test]
fn a_hosts_side_backups_lists_and_folder_move_go_through_its_previews() {
    use pages::Built;
    let restore = Built::side_backup("one", "The Island", true, true, "left-1-Alice-0002.zip");
    assert_eq!(restore.operation, "playerBackupRestore");
    assert_eq!(restore.path, "/api/host/1/profiles/one/backups/players/restore/execute");
    assert_eq!(
        restore.preview,
        Some((
            "/api/host/1/profiles/one/backups/players/restore/preview".into(),
            json!({"fileName": "left-1-Alice-0002.zip"})
        ))
    );
    let delete = Built::side_backup("one", "The Island", false, false, "Config-1.zip");
    assert_eq!(delete.operation, "settingsBackupDelete");
    assert!(delete
        .preview
        .is_some_and(|(path, _)| path.ends_with("/backups/settings/delete/preview")));
    let moved = Built::backup_folder("one", "The Island", "/srv/backups");
    assert_eq!(moved.preview.map(|(_, body)| body), Some(json!({"folder": "/srv/backups"})));
    // Replacing a list sends the whole list; the host works out the rest.
    let set = Built::list_set("one", "The Island", true, &["a".repeat(32)]);
    assert_eq!((set.operation, set.body), ("bansEdit", json!({"set": ["a".repeat(32)]})));
    let new = Built::profile_create("Fresh", "/srv/ark/fresh", "Ragnarok_WP");
    assert_eq!(new.path, "/api/host/1/profiles/create");
    assert!(new.preview.is_none());
}

#[test]
fn update_stopped_on_a_hosts_screens_updates_each_stopped_server_there() {
    let mut operations = OPERATIONS.to_vec();
    operations.push("bulkKillAll");
    let (mut app, commands) = live_host(&operations, json!({}));
    let ctx = egui::Context::default();
    app.dialog = Some(dialogs::Dialog::Bulk {
        kind: home::Bulk::UpdateStopped,
        cluster: None,
    });
    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| app.client_dialog(ui.ctx()));
    output.textures_delta.clear();
    // The question stays until it is answered, and nothing is sent meanwhile.
    assert!(app.dialog.is_some());
    assert!(paths(&commands).is_empty());
    // A cluster's force stop is previewed by the host for that cluster only.
    assert!(app.client_home_dialog(&ctx, &dialogs::Dialog::KillCluster("c1".into())));
    let previews: Vec<(String, Value)> = sent(&commands)
        .into_iter()
        .filter_map(|command| match command {
            Command::Preview { path, body, .. } => Some((path, body)),
            _ => None,
        })
        .collect();
    assert_eq!(
        previews,
        [("/api/host/1/bulk/kill-all/preview".to_owned(), json!({"cluster": "c1"}))]
    );
}

#[test]
fn a_setting_the_host_cant_use_says_so_instead_of_a_switch() {
    let (app, _commands) = live_host(OPERATIONS, json!({"firewallMethod": "none", "cpuPinning": false}));
    assert!(app
        .client_field_why("firewall_rule")
        .is_some_and(|why| why.contains("stored value is kept")));
    assert!(app.client_field_why("cpu_mask").is_some());
    let (windows, _commands) = live_host(OPERATIONS, json!({"firewallMethod": "windows_firewall", "cpuPinning": true}));
    assert_eq!(windows.client_field_why("firewall_rule"), None);
    let ctx = egui::Context::default();
    assert_eq!(
        crate::ui::tests::test_app(&ctx).client_field_why("firewall_rule"),
        None,
        "this PC's own page"
    );
}

#[test]
fn a_question_keeps_naming_its_server_when_the_hosts_list_changes_order() {
    fn texts(shape: &egui::epaint::Shape, into: &mut Vec<String>) {
        match shape {
            egui::epaint::Shape::Text(text) => into.push(text.galley.text().to_owned()),
            egui::epaint::Shape::Vec(shapes) => shapes.iter().for_each(|shape| texts(shape, into)),
            _ => {}
        }
    }
    let (mut app, _commands) = live_host(OPERATIONS, json!({}));
    let ctx = egui::Context::default();
    let frame = |app: &mut App| {
        let mut shown = Vec::new();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| app.client_dialog(ui.ctx()));
        output.textures_delta.clear();
        output.shapes.iter().for_each(|clipped| texts(&clipped.shape, &mut shown));
        shown
    };
    app.dialog = Some(dialogs::Dialog::Kill(0));
    frame(&mut app);
    assert!(frame(&mut app).iter().any(|t| t == "Force stop The Island on Box?"));
    {
        let mut view = lock(&app.client.as_ref().unwrap().session.view);
        view.servers.reverse();
        view.generation += 1;
    }
    app.sync_mirror();
    frame(&mut app);
    let shown = frame(&mut app);
    assert!(shown.iter().any(|t| t == "Force stop The Island on Box?"), "{shown:?}");
}

#[test]
fn a_hosts_page_keeps_its_widget_ids_when_the_draft_card_appears() {
    // The field being typed in keeps its focus only while its id stays the same.
    fn ids_of(ctx: &egui::Context, app: &mut App, name: &str) -> std::collections::HashSet<egui::accesskit::NodeId> {
        let mut found = std::collections::HashSet::new();
        for _ in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let ctx = ui.ctx().clone();
                app.draw_client(ui, &ctx);
            });
            output.textures_delta.clear();
            found = output
                .platform_output
                .accesskit_update
                .map(|update| {
                    update
                        .nodes
                        .into_iter()
                        .filter(|(_, node)| node.label().or(node.value()) == Some(name))
                        .map(|(id, _)| id)
                        .collect()
                })
                .unwrap_or_default();
        }
        found
    }
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let (mut app, _commands) = live_host(OPERATIONS, json!({}));
    app.open_server(0);
    let before = ids_of(&ctx, &mut app, "Name in this app");
    assert!(!before.is_empty());
    assert!(lock(&app.client.as_ref().unwrap().session.view).set_draft("one", "identity_and_network", "session_name", json!("Mine")));
    let after = ids_of(&ctx, &mut app, "Name in this app");
    assert_eq!(before, after, "the draft card moved the page's ids");
}

#[test]
fn stop_options_dialog_never_stops_all_servers_on_a_remote_host() {
    let (mut app, commands) = live_host(OPERATIONS, json!({}));
    let ctx = egui::Context::default();
    app.dialog = Some(dialogs::Dialog::stop_options());
    let drawn = crate::ui::tests::draw_headless(&ctx, crate::ui::tests::TALL, Vec::new(), &mut |ui| {
        app.client_dialog(ui.ctx());
    });
    assert!(!drawn.text.contains("Stop every server on Box?"), "{}", drawn.text);
    crate::ui::tests::click_named(&ctx, crate::ui::tests::TALL, "OK", &mut |ui| {
        app.client_dialog(ui.ctx());
    });
    assert!(app.dialog.is_none());
    let sent = commands.try_iter().filter(|c| matches!(c, Command::Call(..))).count();
    assert_eq!(sent, 0, "edit-only stop options must not send stop commands");
}

#[test]
fn unsaved_raw_dialog_discards_drafts_and_switches_server_on_a_remote_host() {
    let (mut app, _commands) = live_host(OPERATIONS, json!({}));
    let ctx = egui::Context::default();
    app.open_server(0);
    app.settings.draft_for_test();
    assert!(!app.open_server_at(1, Some((Page::Updates, 1))));
    crate::ui::tests::draw_headless(&ctx, crate::ui::tests::TALL, Vec::new(), &mut |ui| {
        app.client_dialog(ui.ctx());
    });
    crate::ui::tests::click_named(&ctx, crate::ui::tests::TALL, "Discard them", &mut |ui| {
        app.client_dialog(ui.ctx());
    });
    assert!(app.dialog.is_none());
    assert!(matches!(app.view, View::Server(1)));
    assert!(app.page == Page::Updates && app.tab == 1);
    assert!(!app.settings.raw_unsaved());
}

#[test]
fn help_follows_the_draft_owner_and_keeps_edits_if_the_destination_disappears() {
    let (mut app, _commands) = live_host(OPERATIONS, json!({}));
    let ctx = egui::Context::default();
    app.open_server(0);
    app.settings.loaded_for = Some(0);
    app.settings.loaded_endpoint = Some("one".into());
    app.settings.draft_for_test();
    app.view = View::AppSettings;
    {
        let mut view = lock(&app.client.as_ref().unwrap().session.view);
        view.servers.reverse();
        view.generation += 1;
    }
    app.sync_mirror();
    assert_eq!(app.current_server, Some(1));
    assert!(!app.open_server_at(0, Some((Page::Updates, 1))));
    crate::ui::tests::draw_headless(&ctx, crate::ui::tests::TALL, Vec::new(), &mut |ui| {
        app.client_dialog(ui.ctx());
    });
    {
        let mut view = lock(&app.client.as_ref().unwrap().session.view);
        view.servers.remove(0);
        view.generation += 1;
    }
    app.sync_mirror();
    crate::ui::tests::click_named(&ctx, crate::ui::tests::TALL, "Discard them", &mut |ui| {
        app.client_dialog(ui.ctx());
    });
    assert!(app.dialog.is_none());
    assert!(app.settings.drafts_unsaved());
    assert!(app.view == View::AppSettings);
    assert_eq!(app.current_server, Some(0));
}

#[test]
fn drafts_card_redacts_password_and_hook_conflicts_and_checks_specific_capabilities() {
    let (app, _commands) = live_host(&["profileEdit"], json!({}));
    let ctx = egui::Context::default();
    let view_arc = app.client.as_ref().unwrap().session.view.clone();
    {
        let mut view = lock(&view_arc);
        view.drafts.push(remote_host::Draft {
            host_id: "stub-host".into(),
            profile_id: "one".into(),
            group: "passwords".into(),
            field: "rcon_password".into(),
            base_revision: "r1".into(),
            base: json!("OldPass"),
            value: json!("NewPass"),
            conflict: Some(remote_host::Theirs {
                value: json!("SuperSecretHostPassword"),
                by: "Alice".into(),
                at_ms: None,
                revision: "r2".into(),
            }),
        });
        view.drafts.push(remote_host::Draft {
            host_id: "stub-host".into(),
            profile_id: remote_host::APP_SETTINGS.into(),
            group: "app".into(),
            field: "hooks".into(),
            base_revision: "r1".into(),
            base: json!([]),
            value: json!([{"name": "Mine", "url": "https://discord.com/api/webhooks/mine-secret"}]),
            conflict: Some(remote_host::Theirs {
                value: json!([{"name": "Alerts", "url": "https://discord.com/api/webhooks/secret-token"}]),
                by: "Bob".into(),
                at_ms: None,
                revision: "r3".into(),
            }),
        });
    }
    let mut send = Vec::new();
    let drawn = crate::ui::tests::draw_headless(&ctx, crate::ui::tests::TALL, Vec::new(), &mut |ui| {
        let mut view = lock(&view_arc);
        drafts_card(ui, &mut view, "one", "The Island", "Box", None, &mut send);
        drafts_card(ui, &mut view, remote_host::APP_SETTINGS, "App settings", "Box", None, &mut send);
    });
    assert!(!drawn.text.contains("SuperSecretHostPassword"), "{}", drawn.text);
    assert!(!drawn.text.contains("NewPass"), "{}", drawn.text);
    assert!(!drawn.text.contains("secret-token"), "{}", drawn.text);
    assert!(!drawn.text.contains("mine-secret"), "{}", drawn.text);
    assert!(drawn.text.contains("Keep mine replaces the host's value"), "{}", drawn.text);
    // Clear conflicts and confirm APP_SETTINGS still cannot save without appSettingsEdit while profileEdit can.
    {
        let mut view = lock(&view_arc);
        for d in &mut view.drafts {
            d.conflict = None;
        }
    }
    let drawn_profile = crate::ui::tests::draw_headless(&ctx, crate::ui::tests::TALL, Vec::new(), &mut |ui| {
        let mut view = lock(&view_arc);
        drafts_card(ui, &mut view, "one", "The Island", "Box", None, &mut send);
    });
    assert!(
        drawn_profile
            .nodes
            .iter()
            .any(|(_, name, disabled, _)| name.starts_with("Save to Box") && !*disabled),
        "profile save should be enabled with profileEdit"
    );
    let drawn_app = crate::ui::tests::draw_headless(&ctx, crate::ui::tests::TALL, Vec::new(), &mut |ui| {
        let mut view = lock(&view_arc);
        drafts_card(ui, &mut view, remote_host::APP_SETTINGS, "App settings", "Box", None, &mut send);
    });
    assert!(
        drawn_app
            .nodes
            .iter()
            .any(|(_, name, disabled, _)| name.starts_with("Save to Box") && *disabled),
        "app settings save should be disabled without appSettingsEdit"
    );
}

#[test]
fn sync_mirror_remaps_loaded_for_and_preserves_current_server_on_reorder() {
    let (mut app, _commands) = live_host(OPERATIONS, json!({}));
    app.open_server(0);
    app.settings.loaded_for = Some(0);
    app.settings.loaded_endpoint = Some("one".into());
    {
        let mut view = lock(&app.client.as_ref().unwrap().session.view);
        view.servers.reverse();
        view.generation += 1;
    }
    app.sync_mirror();
    assert!(matches!(app.view, View::Server(1)));
    assert_eq!(app.current_server, Some(1));
    assert_eq!(app.settings.loaded_for, Some(1));
}

#[test]
fn host_fix_rejects_links_other_than_the_runtime_installer() {
    for url in ["file:///C:/Windows/System32/calc.exe", "https://untrusted.invalid/setup.exe"] {
        let (mut app, _commands) = live_host(OPERATIONS, json!({}));
        let ctx = egui::Context::default();
        {
            let link = app.client.as_mut().unwrap();
            let key = "fix:bad-url".to_owned();
            link.admin.fix_for_test(&key, "one", "The Island");
            lock(&link.session.view).reads.insert(
                key,
                remote_host::Fetched {
                    at: Instant::now(),
                    result: Ok(json!({
                        "link": url
                    })),
                },
            );
        }
        crate::ui::tests::draw_headless(&ctx, crate::ui::tests::TALL, Vec::new(), &mut |ui| {
            app.client_fix_frame(ui.ctx());
        });
        let toasts: Vec<String> = crate::engine::lock(&app.engine.toasts).iter().map(|t| t.text.clone()).collect();
        assert!(
            toasts.iter().any(|t| t.contains("unsupported link")),
            "expected unsafe link rejection toast, got {toasts:?}"
        );
    }
}

#[test]
fn remote_confirm_dino_wipe_sends_destroy_wild_dinos_over_rcon() {
    let (mut app, commands) = live_host(OPERATIONS, json!({}));
    let ctx = egui::Context::default();
    app.dialog = Some(dialogs::Dialog::ConfirmDinoWipe {
        index: 0,
        endpoint: "one".into(),
    });
    let mut draw = |ui: &mut Ui| app.client_dialog(ui.ctx());
    for _ in 0..2 {
        crate::ui::tests::draw_headless(&ctx, crate::ui::tests::TALL, Vec::new(), &mut draw);
    }
    let shown = crate::ui::tests::draw_headless(&ctx, crate::ui::tests::TALL, Vec::new(), &mut draw);
    assert!(
        shown.text.contains("Destroy all wild dinos on The Island on Box?"),
        "{}",
        shown.text
    );
    assert!(!shown.text.contains("Unavailable on this host"), "{}", shown.text);
    crate::ui::tests::click_named(&ctx, crate::ui::tests::TALL, "Destroy wild dinos on Box", &mut draw);
    assert!(app.dialog.is_none());
    let calls = sent(&commands);
    assert!(
        calls.iter().any(|c| matches!(
            c,
            Command::Call(call) if call.operation == "rcon" && call.body["command"] == json!("DestroyWildDinos")
        )),
        "expected DestroyWildDinos RCON command"
    );
}
