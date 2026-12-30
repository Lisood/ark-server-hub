//! Contract tests for the side backups, backup folder, queue, update, live refresh, branch, SteamCMD, bot and link
//! routes, and the list replace on bans and whitelists.

use std::{path::Path, sync::Arc, time::Duration};

use serde_json::{json, Value};

use super::super::{HostApi, Reply};
use crate::{
    config::{Config, Server},
    engine::{lock, Engine, Queued, State},
    host::{TestClock, TestRandom},
    paths::own_dir,
};

const AUTH: &str = "Bearer synthetic-parity";
const OTHER: &str = "Bearer synthetic-parity-two";
const HOST_ID: &str = "fixture-host";
const BASE: &str = "/api/host/1";

fn installed(root: &Path, id: &str, name: &str) -> Server {
    let server = Server {
        name: name.into(),
        endpoint: id.into(),
        folder: root.join(id).to_string_lossy().into_owned(),
        tool_access: 2,
        ..Server::default()
    };
    std::fs::create_dir_all(server.win64()).unwrap();
    std::fs::write(server.server_exe(), b"").unwrap();
    server
}

fn with_api(servers: Vec<Server>, test: impl FnOnce(&HostApi<'_>, &Arc<Engine>)) {
    let dir = own_dir("host-parity-api");
    let clock = Arc::new(TestClock::new(5_000));
    let random = TestRandom::new(43);
    let api = HostApi::open_with_key(&dir, HOST_ID.into(), b"parity-fixture", &clock, &random, 8).unwrap();
    let engine = Engine::new(
        Config {
            servers,
            no_save: true,
            ..Config::default()
        },
        false,
    );
    test(&api, &engine);
}

fn get(api: &HostApi<'_>, engine: &Arc<Engine>, path: &str) -> Reply {
    api.dispatch(engine, "GET", &format!("{BASE}{path}"), "", AUTH, None)
}

fn post_as(api: &HostApi<'_>, engine: &Arc<Engine>, path: &str, body: Value, auth: &str) -> Reply {
    api.dispatch(engine, "POST", &format!("{BASE}{path}"), &body.to_string(), auth, None)
}

fn post(api: &HostApi<'_>, engine: &Arc<Engine>, path: &str, body: Value) -> Reply {
    post_as(api, engine, path, body, AUTH)
}

fn expect(reply: Reply, status: &str) -> Value {
    assert_eq!(reply.0, status, "{}", reply.1);
    reply.1
}

fn expect_error(reply: Reply, status: &str, code: &str) -> Value {
    let body = expect(reply, status);
    assert_eq!(body["error"], code, "{body}");
    body
}

fn wait_until(mut ready: impl FnMut() -> bool) {
    for _ in 0..400 {
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("condition not reached");
}

#[test]
fn every_new_route_is_advertised() {
    with_api(Vec::new(), |api, engine| {
        let probe = api.dispatch(engine, "GET", "/api/host/capabilities", "", AUTH, None);
        let document = expect(probe, "200 OK");
        for (op, _) in super::OPERATIONS {
            assert_eq!(document["operations"][op], 1, "{op} is not advertised");
        }
    });
}

#[test]
fn a_player_backup_is_listed_and_restored_or_deleted_only_through_its_plan() {
    let root = own_dir("host-parity-players");
    let server = installed(&root, "alpha", "Alpha");
    let folder = server.backups_dir().join(crate::backup::PLAYER_FOLDER);
    std::fs::create_dir_all(&folder).unwrap();
    let file = "left-20261130120000-Alice-0002abcdef.zip";
    std::fs::write(folder.join(file), b"not empty").unwrap();
    with_api(vec![server], |api, engine| {
        let listed = expect(get(api, engine, "/profiles/alpha/backups/players"), "200 OK");
        assert_eq!(listed["backups"][0]["fileName"], file, "{listed}");
        assert_eq!(listed["backups"][0]["name"], "Alice");
        assert_eq!(listed["backups"][0]["playerId"], "0002abcdef");
        assert!(listed["backups"][0]["utc"].as_str().is_some_and(|t| t.ends_with('Z')), "{listed}");

        // Names that climb or name another folder are refused before anything is looked up.
        for bad in ["../x.zip", "a/b.zip", ".hidden.zip"] {
            expect_error(
                post(
                    api,
                    engine,
                    "/profiles/alpha/backups/players/delete/preview",
                    json!({"hostId": HOST_ID, "fileName": bad}),
                ),
                "400 Bad Request",
                "invalid_request",
            );
        }
        expect_error(
            post(
                api,
                engine,
                "/profiles/alpha/backups/players/delete/preview",
                json!({"hostId": HOST_ID, "fileName": "missing-20261130120000-Bob-1.zip"}),
            ),
            "404 Not Found",
            "backup_not_found",
        );

        // A restore needs the server stopped.
        engine.live()[0].state = State::Running;
        expect_error(
            post(
                api,
                engine,
                "/profiles/alpha/backups/players/restore/preview",
                json!({"hostId": HOST_ID, "fileName": file}),
            ),
            "409 Conflict",
            "operation_refused",
        );
        engine.live()[0].state = State::Stopped;

        let preview = expect(
            post(
                api,
                engine,
                "/profiles/alpha/backups/players/delete/preview",
                json!({"hostId": HOST_ID, "fileName": file}),
            ),
            "200 OK",
        );
        let plan = preview["plan"]["id"].as_str().unwrap().to_owned();
        assert_eq!(preview["plan"]["targets"]["fileName"], file);
        // Another caller can't use the plan.
        expect_error(
            post_as(
                api,
                engine,
                "/profiles/alpha/backups/players/delete/execute",
                json!({"hostId": HOST_ID, "requestId": "del-other", "planId": plan}),
                OTHER,
            ),
            "403 Forbidden",
            "plan_not_yours",
        );
        let done = expect(
            post(
                api,
                engine,
                "/profiles/alpha/backups/players/delete/execute",
                json!({"hostId": HOST_ID, "requestId": "del-1", "planId": plan}),
            ),
            "202 Accepted",
        );
        assert!(done["jobId"].is_string(), "{done}");
        wait_until(|| !folder.join(file).exists());
        // The same request id answers the same; the plan is used up for any other.
        let again = expect(
            post(
                api,
                engine,
                "/profiles/alpha/backups/players/delete/execute",
                json!({"hostId": HOST_ID, "requestId": "del-1", "planId": plan}),
            ),
            "202 Accepted",
        );
        assert_eq!(again["jobId"], done["jobId"]);
        expect_error(
            post(
                api,
                engine,
                "/profiles/alpha/backups/players/delete/execute",
                json!({"hostId": HOST_ID, "requestId": "del-2", "planId": plan}),
            ),
            "409 Conflict",
            "plan_used",
        );
    });
}

#[test]
fn a_settings_backup_is_made_listed_and_a_changed_one_is_not_restored_from_an_old_plan() {
    let root = own_dir("host-parity-settings");
    let server = installed(&root, "alpha", "Alpha");
    let ini = server.ini_dir();
    std::fs::create_dir_all(&ini).unwrap();
    std::fs::write(ini.join("GameUserSettings.ini"), "[ServerSettings]\nXPMultiplier=2\n").unwrap();
    std::fs::write(ini.join("Game.ini"), "[/script/shootergame.shootergamemode]\n").unwrap();
    with_api(vec![server], |api, engine| {
        expect(get(api, engine, "/profiles/alpha/backups/settings"), "200 OK");
        let made = expect(
            post(
                api,
                engine,
                "/profiles/alpha/backups/settings/create",
                json!({"hostId": HOST_ID, "requestId": "zip-1"}),
            ),
            "202 Accepted",
        );
        assert!(made["jobId"].is_string());
        let mut listed = Value::Null;
        wait_until(|| {
            listed = expect(get(api, engine, "/profiles/alpha/backups/settings"), "200 OK");
            listed["backups"].as_array().is_some_and(|b| b.len() == 1)
        });
        let file = listed["backups"][0]["fileName"].as_str().unwrap().to_owned();
        let preview = expect(
            post(
                api,
                engine,
                "/profiles/alpha/backups/settings/restore/preview",
                json!({"hostId": HOST_ID, "fileName": file}),
            ),
            "200 OK",
        );
        let plan = preview["plan"]["id"].as_str().unwrap().to_owned();
        // The backup is replaced after the preview: the plan no longer holds.
        let path = engine
            .server(0)
            .unwrap()
            .backups_dir()
            .join(crate::backup::SETTINGS_FOLDER)
            .join(&file);
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, [bytes.as_slice(), b"\0"].concat()).unwrap();
        expect_error(
            post(
                api,
                engine,
                "/profiles/alpha/backups/settings/restore/execute",
                json!({"hostId": HOST_ID, "requestId": "restore-1", "planId": plan}),
            ),
            "409 Conflict",
            "plan_stale",
        );
    });
}

#[test]
fn moving_the_backup_folder_accepts_an_absolute_folder_or_an_explicit_reset() {
    let root = own_dir("host-parity-folder");
    let server = installed(&root, "alpha", "Alpha");
    std::fs::create_dir_all(server.backups_dir()).unwrap();
    let new = root.join("elsewhere");
    let default_folder = server.backups_dir_in("");
    with_api(vec![server], |api, engine| {
        engine.use_test_settings_target(&root.join("settings.json"));
        engine.config().no_save = false;
        let reset = expect(
            post(
                api,
                engine,
                "/profiles/alpha/backups/folder/preview",
                json!({"hostId": HOST_ID, "folder": ""}),
            ),
            "200 OK",
        );
        assert_eq!(reset["plan"]["targets"]["to"], json!(default_folder));
        for bad in ["relative/place", "/srv/../etc"] {
            expect_error(
                post(
                    api,
                    engine,
                    "/profiles/alpha/backups/folder/preview",
                    json!({"hostId": HOST_ID, "folder": bad}),
                ),
                "400 Bad Request",
                "invalid_request",
            );
        }
        let preview = expect(
            post(
                api,
                engine,
                "/profiles/alpha/backups/folder/preview",
                json!({"hostId": HOST_ID, "folder": new.to_string_lossy()}),
            ),
            "200 OK",
        );
        assert!(
            preview["plan"]["targets"]["to"]
                .as_str()
                .unwrap()
                .starts_with(&*new.to_string_lossy()),
            "{preview}"
        );
        let plan = preview["plan"]["id"].as_str().unwrap().to_owned();
        expect(
            post(
                api,
                engine,
                "/profiles/alpha/backups/folder/execute",
                json!({"hostId": HOST_ID, "requestId": "move-1", "planId": plan}),
            ),
            "202 Accepted",
        );
        for _ in 0..400 {
            if engine.config().servers[0].backup_dir == new.to_string_lossy() {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let told: Vec<String> = lock(&engine.toasts).iter().map(|t| t.text.clone()).collect();
        panic!("the folder didn't change: {told:?}");
    });
}

#[test]
fn queued_work_updates_and_countdowns_are_called_off_once_per_request_id() {
    let root = own_dir("host-parity-queue");
    let server = installed(&root, "alpha", "Alpha");
    with_api(vec![server], |api, engine| {
        // A start waiting in line shows in the list, and is taken out of it.
        lock(&engine.queue).push_back(Queued::Start(0));
        engine.start_available.store(0, std::sync::atomic::Ordering::Relaxed);
        let list = expect(get(api, engine, "/profiles"), "200 OK");
        assert_eq!(list["profiles"][0]["waiting"], "start", "{list}");
        assert_eq!(list["profiles"][0]["startPosition"], 1);
        assert!(list["startWaitReason"].as_str().unwrap().contains("4 GiB"));
        engine.start_available.store(u64::MAX, std::sync::atomic::Ordering::Relaxed);
        let cancelled = expect(
            post(
                api,
                engine,
                "/profiles/alpha/queue/cancel",
                json!({"hostId": HOST_ID, "requestId": "q-1"}),
            ),
            "200 OK",
        );
        assert_eq!(cancelled["result"], "cancelled");
        assert!(lock(&engine.queue).is_empty());
        let list = expect(get(api, engine, "/profiles"), "200 OK");
        assert!(list["profiles"][0].get("waiting").is_none(), "{list}");
        assert!(list["profiles"][0].get("startPosition").is_none());
        assert!(list.get("startWaitReason").is_none());
        let again = expect(
            post(
                api,
                engine,
                "/profiles/alpha/queue/cancel",
                json!({"hostId": HOST_ID, "requestId": "q-1"}),
            ),
            "200 OK",
        );
        assert_eq!(again["jobId"], cancelled["jobId"]);
        expect_error(
            post(
                api,
                engine,
                "/queue/cancel",
                json!({"hostId": HOST_ID, "requestId": "q-1", "kind": "all"}),
            ),
            "409 Conflict",
            "request_id_reused",
        );

        // Every waiting job.
        lock(&engine.queue).push_back(Queued::Update(0, false));
        expect_error(
            post(
                api,
                engine,
                "/queue/cancel",
                json!({"hostId": HOST_ID, "requestId": "q-2", "kind": "everything"}),
            ),
            "400 Bad Request",
            "invalid_request",
        );
        expect(
            post(
                api,
                engine,
                "/queue/cancel",
                json!({"hostId": HOST_ID, "requestId": "q-3", "kind": "updates"}),
            ),
            "200 OK",
        );
        assert!(lock(&engine.queue).is_empty());

        // An update nobody here started is stopped where it is.
        let none = expect(
            post(
                api,
                engine,
                "/profiles/alpha/update/cancel",
                json!({"hostId": HOST_ID, "requestId": "u-1"}),
            ),
            "200 OK",
        );
        assert_eq!(none["result"], "none");
        engine.live()[0].state = State::Updating;
        let stopping = expect(
            post(
                api,
                engine,
                "/profiles/alpha/update/cancel",
                json!({"hostId": HOST_ID, "requestId": "u-2"}),
            ),
            "200 OK",
        );
        assert_eq!(stopping["result"], "cancelling");
        assert!(engine.live()[0].cancel_job.load(std::sync::atomic::Ordering::Relaxed));
    });
}

#[test]
fn a_refresh_or_branch_switch_the_server_cant_take_is_refused_with_the_reason() {
    let root = own_dir("host-parity-refused");
    let server = installed(&root, "alpha", "Alpha");
    with_api(vec![server], |api, engine| {
        let refused = expect(
            post(
                api,
                engine,
                "/profiles/alpha/live/refresh",
                json!({"hostId": HOST_ID, "requestId": "r-1"}),
            ),
            "409 Conflict",
        );
        assert!(refused["message"].as_str().unwrap().contains("No refresh requested"), "{refused}");
        engine.live()[0].state = State::Running;
        let running = expect(
            post(
                api,
                engine,
                "/profiles/alpha/branch/public",
                json!({"hostId": HOST_ID, "requestId": "b-1"}),
            ),
            "409 Conflict",
        );
        assert!(running["message"].as_str().unwrap().contains("Stop the server"), "{running}");
        expect_error(
            post(
                api,
                engine,
                "/bot/commands",
                json!({"hostId": HOST_ID, "requestId": "bot-1", "action": "sing"}),
            ),
            "400 Bad Request",
            "invalid_request",
        );
        expect_error(
            post(
                api,
                engine,
                "/settings/links/test",
                json!({"hostId": HOST_ID, "requestId": "link-1", "name": "nobody"}),
            ),
            "400 Bad Request",
            "invalid_request",
        );
    });
}

#[test]
fn set_replaces_a_ban_list_or_whitelist_with_the_players_given() {
    let root = own_dir("host-parity-lists");
    let server = installed(&root, "alpha", "Alpha");
    let (a, b, c) = ("a".repeat(32), "b".repeat(32), "c".repeat(32));
    with_api(vec![server], |api, engine| {
        expect(
            post(
                api,
                engine,
                "/profiles/alpha/bans",
                json!({"hostId": HOST_ID, "requestId": "ban-ab", "add": [a, b]}),
            ),
            "202 Accepted",
        );
        let replaced = expect(
            post(
                api,
                engine,
                "/profiles/alpha/bans",
                json!({"hostId": HOST_ID, "requestId": "ban-set", "set": [b, c]}),
            ),
            "202 Accepted",
        );
        let mut bans: Vec<String> = serde_json::from_value(replaced["bans"].clone()).unwrap_or_default();
        bans.sort();
        assert_eq!(bans, [b.clone(), c.clone()], "{replaced}");
        let same = expect(
            post(
                api,
                engine,
                "/profiles/alpha/bans",
                json!({"hostId": HOST_ID, "requestId": "ban-same", "set": [c, b]}),
            ),
            "202 Accepted",
        );
        assert_eq!(same["unchanged"], true);
        // Someone bans a meanwhile; the unchanged set, replayed, answers the same and never lifts that ban.
        expect(
            post(
                api,
                engine,
                "/profiles/alpha/bans",
                json!({"hostId": HOST_ID, "requestId": "ban-a-again", "add": [a]}),
            ),
            "202 Accepted",
        );
        let replayed = expect(
            post(
                api,
                engine,
                "/profiles/alpha/bans",
                json!({"hostId": HOST_ID, "requestId": "ban-same", "set": [c, b]}),
            ),
            "202 Accepted",
        );
        assert_eq!(replayed["unchanged"], true);
        let now = expect(get(api, engine, "/profiles/alpha/bans"), "200 OK");
        assert!(now.to_string().contains(&a), "{now}");
        expect_error(
            post(
                api,
                engine,
                "/profiles/alpha/bans",
                json!({"hostId": HOST_ID, "requestId": "ban-both", "set": [a], "add": [b]}),
            ),
            "400 Bad Request",
            "invalid_request",
        );
        expect(
            post(
                api,
                engine,
                "/profiles/alpha/players/whitelist",
                json!({"hostId": HOST_ID, "requestId": "wl-a", "add": [a]}),
            ),
            "202 Accepted",
        );
        let replaced = expect(
            post(
                api,
                engine,
                "/profiles/alpha/players/whitelist",
                json!({"hostId": HOST_ID, "requestId": "wl-set", "set": [c]}),
            ),
            "202 Accepted",
        );
        assert_eq!(replaced["whitelist"], json!([c]), "{replaced}");
    });
}

#[test]
fn a_new_server_that_cannot_be_saved_is_not_added() {
    let root = own_dir("host-parity-create-unsaved");
    let blocker = root.join("not-a-folder");
    std::fs::write(&blocker, b"").unwrap();
    with_api(Vec::new(), |api, engine| {
        engine.config().no_save = false;
        // Its settings file would sit under a plain file, so the save fails.
        engine.use_test_settings_target(&blocker.join("settings.json"));
        let folder = root.join("new-server").to_string_lossy().into_owned();
        let reply = post(
            api,
            engine,
            "/profiles/create",
            json!({"hostId": HOST_ID, "requestId": "create-1", "name": "Fresh", "folder": folder}),
        );
        assert_ne!(reply.0, "202 Accepted", "{}", reply.1);
        assert!(reply.1.to_string().contains("couldn't be saved"), "{}", reply.1);
        assert!(engine.config().servers.is_empty(), "nothing a restart would lose is left behind");
        assert!(engine.live().is_empty());
    });
}

#[test]
fn a_new_server_takes_who_can_join_and_stays_on_pc_without_it() {
    let root = own_dir("host-parity-create-platforms");
    with_api(Vec::new(), |api, engine| {
        engine.config().no_save = false;
        engine.use_test_settings_target(&root.join("settings.json"));
        let caps = expect(api.dispatch(engine, "GET", "/api/host/capabilities", "", AUTH, None), "200 OK");
        assert_eq!(caps["operations"]["profileCreatePlatforms"], 1, "{caps}");
        let create = |name: &str, platforms: Value| {
            let mut body = json!({"hostId": HOST_ID, "requestId": name, "name": name, "folder": root.join(name)});
            if !platforms.is_null() {
                body["platforms"] = platforms;
            }
            post(api, engine, "/profiles/create", body)
        };
        for wrong in [json!([]), json!(["PC -exec"]), json!("PC"), json!([1])] {
            expect_error(create("wrong", wrong), "400 Bad Request", "invalid_request");
        }
        assert!(engine.config().servers.is_empty());
        expect(create("older", Value::Null), "202 Accepted");
        expect(create("every", json!(["PC", "PS5", "XSX", "WINGDK"])), "202 Accepted");
        let config = engine.config();
        assert_eq!(config.servers[0].platforms, ["PC"], "an older desktop's request");
        assert_eq!(config.servers[1].platforms, ["PC", "PS5", "XSX", "WINGDK"]);
    });
}

#[test]
fn profile_creation_rejects_read_only_settings_then_returns_the_persisted_id() {
    let root = own_dir("host-parity-create-retry");
    let target = root.join("settings.json");
    let folder = root.join("new-server");
    with_api(Vec::new(), |api, engine| {
        engine.use_test_settings_target(&target);
        let create = |request: &str| {
            post(
                api,
                engine,
                "/profiles/create",
                json!({"hostId": HOST_ID, "requestId": request, "name": "Fresh", "folder": folder}),
            )
        };
        let failure = expect_error(create("create-disabled"), "503 Service Unavailable", "state_unavailable");
        assert!(failure.get("profileId").is_none());
        assert!(!target.exists());
        assert!(engine.config().servers.is_empty());
        assert!(engine.live().is_empty());

        engine.config().no_save = false;
        let created = expect(create("create-retry"), "202 Accepted");
        let saved: Config = serde_json::from_slice(&std::fs::read(&target).unwrap()).unwrap();
        assert_eq!(saved.servers.len(), 1);
        let server = &saved.servers[0];
        assert!(!server.endpoint.is_empty());
        assert_eq!(created["profileId"], server.endpoint);
        assert_eq!(created["port"], server.port);
        assert_eq!(created["rconPort"], server.rcon_port);
        assert_eq!(engine.server(0).unwrap().endpoint, server.endpoint);
        assert_eq!(engine.live().len(), 1);
    });
}

#[test]
fn a_force_stop_of_all_says_it_calls_off_a_stopped_servers_waiting_start_too() {
    let root = own_dir("host-parity-kill-all");
    let servers = vec![installed(&root, "alpha", "Alpha"), installed(&root, "beta", "Beta")];
    with_api(servers, |api, engine| {
        engine.live()[0].state = State::Running;
        let plan = expect(post(api, engine, "/bulk/kill-all/preview", json!({"hostId": HOST_ID})), "200 OK")["plan"].clone();
        assert_eq!(plan["targets"]["targets"].as_array().map(Vec::len), Some(1), "{plan}");
        assert!(plan["warnings"].to_string().contains("a stopped server's too"), "{plan}");
    });
}

#[test]
fn bot_commands_requires_host_permission() {
    let op = super::Op::parse("POST", &["bot", "commands"]).expect("bot commands route");
    #[cfg(target_os = "linux")]
    assert_eq!(op.permission(), super::super::operators::Set::Host);
    #[cfg(not(target_os = "linux"))]
    assert!(op.host_wide(), "bot commands must be blocked for legacy credentials");
}
