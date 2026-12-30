use super::*;
use crate::config::Config;
use crate::engine::State;

fn engine() -> Arc<Engine> {
    let servers = [0, 1, CONTROL].map(|tool_access| Server {
        name: format!("server {tool_access}"),
        endpoint: format!("server-{tool_access}"),
        tool_access,
        ..Default::default()
    });
    Engine::new(
        Config {
            cli_enabled: true,
            servers: servers.into(),
            ..Default::default()
        },
        false,
    )
}

fn request(engine: &Arc<Engine>, method: &str, path: &str, body: Value) -> Value {
    let line = json!({ "v": 1, "method": method, "path": path, "body": body, "source": "mcp", "client": "Test client" }).to_string() + "\n";
    serde_json::from_str(&answer(engine, line.as_bytes(), &Peer::default())).unwrap()
}

fn server_request(engine: &Arc<Engine>, index: usize, method: &str, tail: &str, body: Value, status: u16) -> Value {
    *lock(&engine.tool_limits) = Default::default();
    let id = web::api_id(&engine.config().servers, index);
    let reply = request(engine, method, &format!("/api/v1/servers/{id}/{tail}"), body);
    assert_eq!(reply["status"], status, "{method} {tail}: {reply}");
    reply["body"].clone()
}

#[test]
fn routes_follow_server_access_and_dispatch_reads() {
    let engine = engine();
    let player = "0123456789abcdef0123456789abcdef";
    {
        let mut config = engine.config();
        config.cli_allow_risky = true;
        config.check_duplicate_sessions = true;
        config.servers[0].session_name = "duplicate".into();
        config.servers[1].session_name = "duplicate".into();
        config.servers[1].name = "Visible fixture".into();
        config.servers[1].server_password = "fixture-private-word".into();
    }
    engine.live()[1].players.push(crate::logwatch::Player {
        name: "a\u{202e}\u{200d}fixture-private-word".into(),
        id: player.into(),
        profile: String::new(),
    });
    for tail in ["players", "bans", "whitelist", "mods", "settings?file=game", "schedule", "checks"] {
        assert_eq!(
            server_request(&engine, 0, "GET", tail, Value::Null, 404)["error"],
            "server_not_found"
        );
    }
    for tail in ["chat", "broadcast", "whitelist", "mods", "settings", "schedule", "wipe"] {
        assert_eq!(
            server_request(&engine, 0, "POST", tail, Value::Null, 404)["error"],
            "server_not_found"
        );
        assert_eq!(server_request(&engine, 1, "POST", tail, Value::Null, 403)["error"], "watch_only");
    }
    let players = server_request(&engine, 1, "GET", "players", Value::Null, 200);
    assert_eq!(players["players"], json!([{ "id": player, "name": "a[hidden]" }]));
    let checks = server_request(&engine, 1, "GET", "checks", Value::Null, 200);
    assert_eq!(
        checks["checks"],
        json!([
            { "level": "problem", "text": "Visible fixture isn't installed yet" },
            // The hidden one isn't counted.
            { "level": "advice", "text": "2 servers have alerts turned on without a working webhook link, so they aren't sent. Add a link or turn them off." }
        ])
    );
    let body = server_request(&engine, 2, "POST", "wipe", Value::Null, 428);
    assert_eq!(body["error"], "confirmation_required");
}

#[test]
fn whitelist_and_bans_dispatch_without_exposing_shared_writes() {
    let engine = engine();
    let root = std::env::temp_dir().join(crate::config::new_id());
    engine.config().servers[2].folder = root.to_string_lossy().into_owned();
    let server = engine.server(2).unwrap();
    let player = "0123456789abcdef0123456789abcdef";
    std::fs::create_dir_all(server.win64()).unwrap();
    std::fs::write(server.ban_list(), format!("{player},{player},0\r\n")).unwrap();
    let get = |tail| server_request(&engine, 2, "GET", tail, Value::Null, 200);
    let post = |tail: &str, body, status| server_request(&engine, 2, "POST", tail, body, status);
    assert_eq!(get("bans")["bans"], json!([player]));
    assert_eq!(get("whitelist")["whitelist"], json!([]));
    assert_eq!(
        post("whitelist", json!({ "add": [player, "bogus"] }), 400)["error"],
        "invalid_player_id"
    );
    assert!(!server.join_list().exists());
    assert_eq!(
        post("whitelist", json!({ "add": [player.to_ascii_uppercase()] }), 200)["status"],
        "completed"
    );
    assert_eq!(get("whitelist")["whitelist"], json!([player]));
    assert_eq!(post("whitelist", json!({ "remove": [player] }), 200)["status"], "completed");
    assert_eq!(get("whitelist")["whitelist"], json!([]));
    engine.config().servers[1].folder = server.folder.clone();
    for (tail, body) in [
        ("whitelist".to_string(), json!({ "add": [player] })),
        (format!("players/{player}/ban"), Value::Null),
        (format!("players/{player}/unban"), Value::Null),
        ("mods".to_string(), json!({ "add": [101] })),
        (
            "settings".to_string(),
            json!({ "file": "game", "section": "Test", "key": "X", "value": "1" }),
        ),
    ] {
        assert_eq!(post(&tail, body, 403)["error"], "affects_hidden_server", "{tail}");
    }
    assert_eq!(post("players/not-an-id/ban", Value::Null, 400)["error"], "invalid_player_id");
    assert_eq!(post("bans/all", json!({ "player": player }), 404)["error"], "not_found");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn mod_and_schedule_dispatch_keep_running_locks_and_apply_valid_edits() {
    let engine = engine();
    {
        let mut config = engine.config();
        config.no_save = true;
        config.lock_while_running = true;
        config.servers[2].auto_start = false;
        config.servers[2].auto_update = true;
    }
    {
        let mut live = engine.live();
        live[2].state = State::Running;
        live[2].auto_start_paused_until = Some(Instant::now());
    }
    let post = |tail, body, status| server_request(&engine, 2, "POST", tail, body, status);
    let get = |tail| server_request(&engine, 2, "GET", tail, Value::Null, 200);
    assert_eq!(post("mods", json!({ "add": [101] }), 409)["error"], "locked_while_running");
    assert_eq!(
        post("mods", json!({ "add": [101, 101, 102], "force": true }), 200)["status"],
        "completed"
    );
    assert_eq!(
        post("mods", json!({ "set": { "id": 101, "disabled": true }, "force": true }), 200)["status"],
        "completed"
    );
    assert_eq!(post("mods", json!({ "remove": 102, "force": true }), 200)["status"], "completed");
    assert_eq!(
        get("mods")["mods"],
        json!([{ "id": 101, "name": null, "disabled": true, "dev": false, "passive": false }])
    );
    assert_eq!(
        post("mods", json!({ "remove": 101, "add": [103], "force": true }), 400)["error"],
        "invalid_mod_edit"
    );
    assert_eq!(
        post(
            "schedule",
            json!({ "fields": { "auto_start": true, "next_wipe": "2040-01-01" } }),
            400
        )["error"],
        "invalid_schedule"
    );
    assert_eq!(get("schedule")["fields"]["auto_start"], false);
    {
        let mut live = engine.live();
        live[2].state = State::Stopping;
        live[2].in_countdown = true;
    }
    assert_eq!(
        post(
            "schedule",
            json!({ "fields": { "auto_start": true, "auto_update": false, "restart_time": "03:15" } }),
            200
        )["status"],
        "completed"
    );
    let fields = get("schedule")["fields"].clone();
    assert_eq!(fields["restart_time"], "03:15");
    assert_eq!(fields["auto_start"], true);
    assert_eq!(fields["auto_update"], false);
    assert!(engine.live()[2].auto_start_paused_until.is_none());
    assert!(engine.live()[2].cancel.load(Ordering::Relaxed));
}

#[test]
fn schedule_edits_that_can_wipe_or_update_need_that_access() {
    let engine = engine();
    let root = std::env::temp_dir().join(crate::config::new_id());
    let id = web::api_id(&engine.config().servers, 2);
    {
        let mut config = engine.config();
        config.no_save = true;
        config.servers[2].folder = root.to_string_lossy().into_owned();
        config.servers[2].next_wipe = Some("2040-01-01".into());
    }
    let post = |body, status| server_request(&engine, 2, "POST", "schedule", body, status);
    let later = json!({ "fields": { "restart_time": "04:00" } });
    assert_eq!(post(later.clone(), 403)["error"], "risky_disabled");
    engine.config().cli_allow_risky = true;
    assert_eq!(post(later, 428)["error"], "confirmation_required");
    let confirmed = json!({ "fields": { "restart_time": "04:00" }, "confirm": id });
    engine.config().servers[0].folder = root.to_string_lossy().into_owned();
    assert_eq!(post(confirmed.clone(), 403)["error"], "affects_hidden_server");
    assert_eq!(engine.server(2).unwrap().restart_time, Server::default().restart_time);
    engine.config().servers[0].folder = root.join("other").to_string_lossy().into_owned();
    assert_eq!(post(confirmed, 200)["status"], "completed");
    assert_eq!(engine.server(2).unwrap().restart_time, "04:00");
    // Turning on updates reaches the shared install; turning them off doesn't.
    {
        let mut config = engine.config();
        config.servers[2].next_wipe = None;
        config.servers[2].auto_update = false;
        config.servers[2].restart_update = false;
        config.servers[2].restart_every_hours = 0;
        config.servers[0].folder = root.to_string_lossy().into_owned();
    }
    for field in ["auto_update", "restart_update"] {
        assert_eq!(
            post(json!({ "fields": { field: true } }), 403)["error"],
            "affects_hidden_server",
            "{field}"
        );
    }
    assert_eq!(
        post(json!({ "fields": { "restart_every_hours": 6 } }), 403)["error"],
        "affects_hidden_server"
    );
    assert_eq!(
        post(json!({ "fields": { "restart_update": false, "restart_time": "05:00" } }), 200)["status"],
        "completed"
    );
    assert_eq!(
        post(json!({ "fields": { "restart_time": "nope" } }), 400)["error"],
        "invalid_schedule"
    );
    // With auto update already on, any restart starts again through an update first.
    engine.config().servers[2].auto_update = true;
    for (field, value) in [("restart_enabled", json!(true)), ("memory_restart_gb", json!(8))] {
        assert_eq!(
            post(json!({ "fields": { field: value } }), 403)["error"],
            "affects_hidden_server",
            "{field}"
        );
    }
}

#[cfg(windows)]
#[test]
fn settings_dispatch_redacts_and_keeps_secrets_and_a_safety_copy() {
    let engine = engine();
    let root = std::env::temp_dir().join(crate::config::new_id());
    {
        let mut config = engine.config();
        config.servers[2].folder = root.to_string_lossy().into_owned();
        config.lock_while_running = true;
    }
    engine.use_test_settings_target(&root.join("app").join("config.json"));
    let server = engine.server(2).unwrap();
    let path = server.ini_dir().join("GameUserSettings.ini");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let original = concat!(
        "[ServerSettings]\r\nServerAdminPassword=fixture-keep-private\r\nXPMultiplier=1\r\n",
        "AdminListURL=https://example.invalid/private.txt\r\n",
    );
    std::fs::write(&path, original).unwrap();
    let get = |tail, status| server_request(&engine, 2, "GET", tail, Value::Null, status);
    let post = |body, status| server_request(&engine, 2, "POST", "settings", body, status);
    assert_eq!(
        get("settings?file=gus", 200)["lines"],
        json!(["[ServerSettings]", "ServerAdminPassword=", "XPMultiplier=1", "AdminListURL="])
    );
    assert_eq!(get("settings?file=other", 400)["error"], "invalid_file");
    assert_eq!(
        post(
            json!({ "file": "gus", "section": "ServerSettings", "key": "ServerAdminPassword", "value": "new" }),
            400
        )["error"],
        "invalid_setting"
    );
    engine.live()[2].state = State::Running;
    let mut edit = json!({ "file": "gus", "section": "ServerSettings", "key": "XPMultiplier", "value": "2" });
    assert_eq!(post(edit.clone(), 409)["error"], "locked_while_running");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    edit["force"] = json!(true);
    assert_eq!(post(edit, 200)["status"], "completed");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        original.replace("Multiplier=1", "Multiplier=2")
    );
    assert_eq!(get("settings?file=gus", 200)["lines"][2], "XPMultiplier=2");
    assert_eq!(engine.server(2).unwrap().pending_files.len(), 1);
    assert!(server
        .backups_dir()
        .join(crate::backup::SETTINGS_FOLDER)
        .read_dir()
        .unwrap()
        .any(|e| crate::backup::is_archive(&e.unwrap().path())));
    engine.config().servers[1].folder = root.join("other").to_string_lossy().into_owned();
    let sibling_ini = engine.server(1).unwrap().ini_dir();
    std::fs::create_dir_all(sibling_ini.parent().unwrap()).unwrap();
    assert!(crate::paths::junction(&sibling_ini, &server.ini_dir()));
    let blocked = post(
        json!({ "file": "gus", "section": "ServerSettings", "key": "XPMultiplier", "value": "3", "force": true }),
        403,
    );
    assert_eq!(blocked["error"], "affects_hidden_server");
    assert_eq!(get("settings?file=gus", 200)["lines"][2], "XPMultiplier=2");
    std::fs::remove_dir(sibling_ini).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_setting_value_with_hidden_text_is_refused() {
    let engine = engine();
    let root = std::env::temp_dir().join(crate::config::new_id());
    engine.config().servers[2].folder = root.to_string_lossy().into_owned();
    let path = engine.server(2).unwrap().ini_dir().join("GameUserSettings.ini");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let text = "[ServerSettings]\r\nServerAdminPassword=fixture-keep-private\r\nMessage=Ask fixture-keep-private\r\n";
    std::fs::write(&path, text).unwrap();
    // A value read back as the tool was shown it would put the placeholder in place of the secret.
    let edit = json!({ "file": "gus", "section": "ServerSettings", "key": "Message", "value": "Ask [hidden]" });
    assert_eq!(server_request(&engine, 2, "POST", "settings", edit, 409)["error"], "redacted_value");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_setting_edit_is_refused_while_another_server_on_the_file_has_edits_waiting() {
    let engine = engine();
    let root = std::env::temp_dir().join(crate::config::new_id());
    {
        let mut config = engine.config();
        config.servers[2].folder = root.to_string_lossy().into_owned();
        config.servers[1].folder = config.servers[2].folder.clone();
        config.servers[1].tool_access = CONTROL;
        config.servers[1].pending_ini.push([
            "Game.ini".into(),
            "/script/shootergame.shootergamemode".into(),
            "bX".into(),
            "True".into(),
        ]);
    }
    let path = engine.server(2).unwrap().ini_dir().join("Game.ini");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let text = "[/script/shootergame.shootergamemode]\r\nbX=False\r\n";
    std::fs::write(&path, text).unwrap();
    let edit = json!({ "file": "game", "section": "/script/shootergame.shootergamemode", "key": "bY", "value": "True" });
    assert_eq!(
        server_request(&engine, 2, "POST", "settings", edit, 409)["error"],
        "pending_edits_conflict"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    assert_eq!(engine.live()[1].state, State::Stopped, "released");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn settings_read_keeps_long_lines_and_refuses_oversized_files() {
    let engine = engine();
    let root = std::env::temp_dir().join(crate::config::new_id());
    engine.config().servers[2].folder = root.to_string_lossy().into_owned();
    let path = engine.server(2).unwrap().ini_dir().join("Game.ini");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let long = format!("ConfigOverrideItemCraftingCosts={}", "x".repeat(600));
    std::fs::write(&path, format!("[/script/shootergame.shootergamemode]\r\n{long}\r\n")).unwrap();
    assert_eq!(
        server_request(&engine, 2, "GET", "settings?file=game", Value::Null, 200)["lines"][1],
        long
    );
    let twice = "[/script/shootergame.shootergamemode]\r\nbAllowFlyerSpeedLeveling=False\r\nbAllowFlyerSpeedLeveling=True\r\n";
    std::fs::write(&path, twice).unwrap();
    let edit =
        json!({ "file": "game", "section": "/script/shootergame.shootergamemode", "key": "bAllowFlyerSpeedLeveling", "value": "True" });
    let refused = server_request(&engine, 2, "POST", "settings", edit, 409);
    assert_eq!(refused["error"], "duplicate_key");
    assert!(refused["message"].as_str().unwrap().contains("2 times"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), twice);
    // Not valid text either: the size is refused before the file is decoded.
    std::fs::write(
        &path,
        [b"[/script/shootergame.shootergamemode]\r\nX=\xff".as_slice(), &[b'x'; 1 << 20]].concat(),
    )
    .unwrap();
    assert_eq!(
        server_request(&engine, 2, "GET", "settings?file=game", Value::Null, 413)["error"],
        "settings_too_large"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn wipe_dispatch_requires_access_and_keeps_a_backup() {
    let engine = engine();
    let root = std::env::temp_dir().join(crate::config::new_id());
    {
        let mut config = engine.config();
        config.servers[2].folder = root.to_string_lossy().into_owned();
        config.servers[2].next_wipe = None;
    }
    let server = engine.server(2).unwrap();
    let id = web::api_id(&engine.config().servers, 2);
    let saves = server.saves_dir();
    let world = saves.join(format!("{}.ark", server.map));
    std::fs::create_dir_all(&saves).unwrap();
    std::fs::write(&world, "fixture world").unwrap();
    let post = |body, status| server_request(&engine, 2, "POST", "wipe", body, status);
    assert_eq!(post(json!({ "confirm": id }), 403)["error"], "risky_disabled");
    assert_eq!(std::fs::read_to_string(&world).unwrap(), "fixture world");
    {
        let mut config = engine.config();
        config.cli_allow_risky = true;
        config.servers[0].folder = server.folder.clone();
    }
    assert_eq!(post(json!({ "confirm": id }), 403)["error"], "affects_hidden_server");
    assert!(world.is_file());
    engine.config().servers[0].folder.clear();
    engine.live()[2].state = State::Running;
    assert_eq!(post(json!({ "confirm": id }), 409)["error"], "wipe_failed");
    assert!(world.is_file());
    engine.live()[2].state = State::Stopped;
    assert_eq!(post(json!({ "confirm": id }), 200)["status"], "completed");
    assert!(!world.exists());
    assert!(server
        .backups_dir()
        .read_dir()
        .unwrap()
        .any(|e| crate::backup::is_archive(&e.unwrap().path())));
    assert_eq!(engine.live()[2].state, State::Stopped);
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn chat_and_broadcast_dispatch_only_send_their_own_commands() {
    use std::io::Write;
    use std::net::TcpListener;
    use std::time::Duration;

    let engine = engine();
    let post = |tail, body, status| server_request(&engine, 2, "POST", tail, body, status);
    assert_eq!(
        post("chat", json!({ "text": "hi\nDestroyWildDinos" }), 400)["error"],
        "invalid_message"
    );
    assert_eq!(
        post("broadcast", json!({ "text": "hi|DestroyWildDinos" }), 400)["error"],
        "invalid_message"
    );
    assert_eq!(post("chat", json!({ "text": "hi" }), 409)["error"], "chat_failed");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    {
        let mut config = engine.config();
        let server = &mut config.servers[2];
        server.rcon_port = listener.local_addr().unwrap().port();
        server.rcon_enabled = true;
        server.rcon_password = "fixture-login".into();
        server.broadcast_mod = true;
        server.broadcast_command = "DestroyWildDinos".into();
        let mut live = engine.live();
        live[2].state = State::Running;
        live[2].process = crate::process::Process::open_or_watch(std::process::id());
        live[2].run_binds = Some(crate::launch::effective(server));
        live[2].run_password = Some(server.rcon_password.clone());
    }
    let console = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (login, _, _) = crate::rcon::read_packet(&mut stream).unwrap();
        stream.write_all(&crate::rcon::packet(login, 2, "")).unwrap();
        for expected in ["ServerChat Hello", "Broadcast Look up"] {
            let (id, _, command) = crate::rcon::read_packet(&mut stream).unwrap();
            assert_eq!(command, expected);
            stream.write_all(&crate::rcon::packet(id, 0, "ok")).unwrap();
        }
    });
    for (tail, message) in [("chat", "Hello"), ("broadcast", "Look up")] {
        let done = post(tail, json!({ "text": message }), 200);
        assert_eq!(done["status"], "completed");
        assert_eq!(done["response"], "ok");
        assert_eq!(done["responseComplete"], true);
    }
    console.join().unwrap();
}

#[test]
fn policy_hides_servers_and_checks_control_and_confirmation() {
    let engine = engine();
    let [hidden, watch, control] = std::array::from_fn(|i| web::api_id(&engine.config().servers, i));
    let path = |id: &str, tail: &str| format!("/api/v1/servers/{id}{tail}");
    let hidden_reply = request(&engine, "GET", &path(&hidden, ""), Value::Null);
    assert_eq!(hidden_reply["status"], 404);
    assert_eq!(hidden_reply["body"]["error"], "server_not_found");
    assert_eq!(hidden_reply, request(&engine, "POST", &path(&hidden, "/start"), Value::Null));
    let unknown = request(&engine, "GET", &path("unknown", ""), Value::Null);
    assert_eq!(unknown["status"], 404);
    assert_eq!(unknown.to_string().replace("unknown", &hidden), hidden_reply.to_string());

    for (id, route, body, status, error) in [
        (&watch, "/start", json!(null), 403, "watch_only"),
        (&control, "/kill", json!({ "confirm": control }), 403, "risky_disabled"),
        (&control, "/stop", json!({ "minutes": 0 }), 403, "risky_disabled"),
        (
            &control,
            "/backups/file/restore",
            json!({ "allowOtherServer": true }),
            403,
            "not_allowed_over_pipe",
        ),
    ] {
        let reply = request(&engine, "POST", &path(id, route), body);
        assert_eq!(reply["status"], status, "{reply}");
        assert_eq!(reply["body"]["error"], error);
    }
    engine.config().cli_allow_risky = true;
    let reply = request(&engine, "POST", &path(&control, "/kill"), json!({ "confirm": watch }));
    assert_eq!(reply["status"], 428);
    assert_eq!(reply["body"]["error"], "confirmation_required");
    assert_eq!(reply["body"]["id"], control);
}

#[test]
fn filters_list_and_checks_shared_install() {
    let engine = engine();
    let reply = request(&engine, "GET", "/api/v1/servers", Value::Null);
    assert_eq!(reply["status"], 200);
    assert_eq!(reply["body"].as_array().unwrap().len(), 2);
    assert!(!reply.to_string().contains("server 0"));
    {
        let mut config = engine.config();
        config.servers[0].folder = String::from("C:/test-hub-shared-install");
        config.servers[2].folder = config.servers[0].folder.clone();
    }
    let id = web::api_id(&engine.config().servers, 2);
    let reply = request(&engine, "POST", &format!("/api/v1/servers/{id}/update"), Value::Null);
    assert_eq!(reply["status"], 403);
    assert_eq!(reply["body"]["error"], "affects_hidden_server");
    assert!(!reply.to_string().contains("server 0"));
    engine.config().servers[0].folder.clear();
    *lock(&engine.tool_limits) = Default::default();
    let reply = request(&engine, "POST", &format!("/api/v1/servers/{id}/update"), Value::Null);
    assert_eq!(reply["status"], 409, "{reply}");
    assert_eq!(reply["body"]["error"], "not_installed");
}

#[test]
fn reg_f2_a_server_taken_from_a_tool_during_its_update_is_answered_as_tools_see_it_now() {
    let engine = engine();
    let root = crate::paths::TestDir::new("f2-pipe-taken");
    {
        let mut config = engine.config();
        config.no_save = true;
        config.servers[2].folder = root.to_string_lossy().into_owned();
    }
    let exe = engine.server(2).unwrap().server_exe();
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    std::fs::write(&exe, "").unwrap();
    engine.live()[2].state = State::Running;
    let id = web::api_id(&engine.config().servers, 2);
    let session = engine.server(2).unwrap().session_name;
    let update = |access: u8| {
        let worker = engine.clone();
        Engine::before_update_stop(Box::new(move || worker.config().servers[2].tool_access = access));
        *lock(&engine.tool_limits) = Default::default();
        let reply = request(&engine, "POST", &format!("/api/v1/servers/{id}/update"), Value::Null);
        engine.config().servers[2].tool_access = CONTROL;
        reply
    };
    // Hidden meanwhile: exactly as a server that isn't there, nothing of it in the reply.
    assert_eq!(
        update(0),
        json!({ "v": 1, "status": 404, "body": { "error": "server_not_found", "id": id } })
    );
    // Watch only meanwhile: the usual refusal.
    assert_eq!(
        update(1),
        json!({ "v": 1, "status": 403, "body": {
            "error": "watch_only", "message": "This server is set to Watch only.", "action": "update", "id": id, "sessionName": session,
        } })
    );
    assert_eq!(engine.live()[2].state, State::Running, "nothing was stopped");
}

#[test]
fn reg_f2_a_tool_update_of_a_running_server_keeps_its_id_and_hears_a_cancel() {
    let engine = engine();
    let root = crate::paths::TestDir::new("f2-pipe-update");
    {
        let mut config = engine.config();
        config.no_save = true;
        config.restart_countdown = 5;
        config.steamcmd_path = std::env::current_exe().unwrap().to_string_lossy().into_owned();
        config.servers[2].folder = root.to_string_lossy().into_owned();
    }
    let exe = engine.server(2).unwrap().server_exe();
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    std::fs::write(&exe, "").unwrap();
    for entry in engine.live().iter_mut() {
        entry.state = State::Running;
    }
    // Hidden from tools, and Watch only, as for any other action.
    assert_eq!(
        server_request(&engine, 0, "POST", "update", Value::Null, 404)["error"],
        "server_not_found"
    );
    assert_eq!(
        server_request(&engine, 1, "POST", "update", Value::Null, 403)["error"],
        "watch_only"
    );
    // No warning at all is as risky as a restart without one.
    let zero = json!({ "minutes": 0 });
    assert_eq!(server_request(&engine, 2, "POST", "update", zero, 403)["error"], "risky_disabled");
    // So is a server whose own update warning is none.
    engine.config().restart_countdown = 0;
    assert_eq!(
        server_request(&engine, 2, "POST", "update", Value::Null, 403)["error"],
        "risky_disabled"
    );
    engine.config().restart_countdown = 5;
    assert_eq!(engine.live()[2].state, State::Running);
    let accepted = server_request(&engine, 2, "POST", "update", Value::Null, 202);
    assert_eq!(accepted["status"], "started", "{accepted}");
    assert_eq!((&accepted["minutes"], &accepted["restart"]), (&json!(5), &json!(true)));
    let id = accepted["updateId"].as_str().expect("the update has its own id").to_owned();
    assert!(accepted["requestedAt"].is_string());
    let path = format!("/api/v1/servers/{}", web::api_id(&engine.config().servers, 2));
    let ours = || {
        *lock(&engine.tool_limits) = Default::default();
        let details = request(&engine, "GET", &path, Value::Null)["body"].clone();
        details["updates"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|update| update["id"] == id)
            .cloned()
    };
    assert_eq!(ours().expect("tracked from the start")["ok"], Value::Null, "nothing has ended yet");
    // Called off in the countdown: the wait hears the update didn't happen, not that it is still to come.
    assert_eq!(
        server_request(&engine, 2, "POST", "cancel", Value::Null, 200)["status"],
        "completed"
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    while ours().is_some_and(|update| update["ok"].is_null()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let ended = ours().unwrap();
    assert_eq!(ended["ok"], false, "{ended}");
    assert!(ended["finishedAt"].is_string());
    // With risky actions allowed, no warning still needs the server's id as confirmation, and goes ahead with it.
    engine.config().cli_allow_risky = true;
    // Nothing is left of the game this test stands in for, so the state is put back by hand.
    engine.live()[2].state = State::Running;
    let zero = json!({ "minutes": 0 });
    let asked = server_request(&engine, 2, "POST", "update", zero, 428);
    assert_eq!(asked["error"], "confirmation_required");
    assert_eq!(engine.live()[2].state, State::Running);
    let confirm = web::api_id(&engine.config().servers, 2);
    let accepted = server_request(&engine, 2, "POST", "update", json!({ "minutes": 0, "confirm": confirm }), 202);
    assert_eq!((&accepted["status"], &accepted["minutes"]), (&json!("started"), &json!(0)));
}

#[test]
fn reg_f2_a_tool_cancels_an_update_countdown_only_when_it_controls_every_server_it_stops() {
    let engine = engine();
    let shared = crate::paths::TestDir::new("f2-pipe-cancel");
    std::fs::create_dir_all(&*shared).unwrap();
    {
        let mut config = engine.config();
        config.no_save = true;
        config.restart_countdown = 5;
        for index in [1, 2] {
            config.servers[index].folder = shared.to_string_lossy().into_owned();
        }
    }
    for entry in engine.live().iter_mut() {
        entry.state = State::Running;
    }
    // Asked from the app, the update stops the Watch only server 1 with server 2.
    let (_, also) = engine.update_running_as(2, "server-2", None, false, None).unwrap();
    assert_eq!(also, ["server 1"]);
    let reply = server_request(&engine, 2, "POST", "cancel", Value::Null, 403);
    assert_eq!(reply["error"], "affects_hidden_server");
    let live = engine.live();
    assert!(live
        .iter()
        .skip(1)
        .all(|entry| entry.in_countdown && !entry.cancel.load(std::sync::atomic::Ordering::Relaxed)));
    drop(live);
    assert!(engine.cancel_countdown_as(2, "server-2"), "the app itself can");
}

#[test]
fn reg_f2_a_hidden_peer_on_the_install_keeps_a_tool_from_updating_a_running_server() {
    let engine = engine();
    {
        let mut config = engine.config();
        config.servers[0].folder = String::from("C:/test-hub-f2-shared-install");
        config.servers[2].folder = config.servers[0].folder.clone();
    }
    for entry in engine.live().iter_mut() {
        entry.state = State::Running;
    }
    let reply = server_request(&engine, 2, "POST", "update", Value::Null, 403);
    assert_eq!(reply["error"], "affects_hidden_server");
    assert!(!reply.to_string().contains("server 0"));
    assert!(
        engine.live().iter().all(|entry| entry.state == State::Running),
        "nothing was stopped"
    );
    // Not installed is still said first for a server tools may update.
    engine.config().servers[0].folder.clear();
    assert_eq!(
        server_request(&engine, 2, "POST", "update", Value::Null, 409)["error"],
        "not_installed"
    );
    assert_eq!(engine.live()[2].state, State::Running);
}

#[test]
fn a_tool_update_records_its_own_result_in_the_server_details() {
    let engine = engine();
    let id = web::api_id(&engine.config().servers, 2);
    let details = || request(&engine, "GET", &format!("/api/v1/servers/{id}"), Value::Null)["body"]["lastUpdate"].clone();
    let (earlier, ignored) = std::sync::mpsc::channel();
    let older = Local::now() - TimeDelta::seconds(5);
    web::track_update(&engine, "server-2", "older", older, ignored);
    let (done, finished) = std::sync::mpsc::channel();
    let requested = Local::now();
    web::track_update(&engine, "server-2", "newer", requested, finished);
    assert_eq!(
        details(),
        json!({ "id": "newer", "requestedAt": requested.to_rfc3339(), "finishedAt": null, "ok": null })
    );
    // The earlier request ending can't stand in for this one.
    earlier.send(true).unwrap();
    done.send(false).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while engine.live()[2].updates.iter().any(|(_, (_, result))| result.is_none()) && Instant::now() < deadline {
        std::thread::yield_now();
    }
    *lock(&engine.tool_limits) = Default::default();
    let last = details();
    assert_eq!(last["requestedAt"], requested.to_rfc3339());
    assert_eq!(last["ok"], false, "{last}");
    assert!(last["finishedAt"].is_string());
}

#[test]
fn requests_joining_one_queued_update_all_see_when_it_finished() {
    let engine = engine();
    let (first, second) = (Local::now() - TimeDelta::seconds(5), Local::now());
    let senders = [(first, "first"), (second, "second")].map(|(requested, id)| {
        let (done, finished) = std::sync::mpsc::channel();
        web::track_update(&engine, "server-2", id, requested, finished);
        done
    });
    // Only so a time taken before the result came would be told apart from one taken after it.
    std::thread::sleep(Duration::from_millis(50));
    let ended = Local::now();
    // The queued job's turn tells everyone bound to it.
    senders.iter().for_each(|done| done.send(true).unwrap());
    let deadline = Instant::now() + Duration::from_secs(60);
    while engine.live()[2].updates.iter().any(|(_, (_, result))| result.is_none()) && Instant::now() < deadline {
        std::thread::yield_now();
    }
    let updates = engine.live()[2].updates.clone();
    assert_eq!(updates.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["first", "second"]);
    for (_, (requested, result)) in updates {
        let (finished, ok) = result.expect("each request records the update's end");
        assert!(ok);
        assert!(
            finished >= ended,
            "finished {finished} is when the result came, not before the job ended at {ended}"
        );
        assert!(finished > requested);
    }
}

#[test]
fn a_finished_tool_update_keeps_its_result_once_a_later_one_starts() {
    let engine = engine();
    let root = std::env::temp_dir().join(crate::config::new_id());
    {
        let mut config = engine.config();
        config.no_save = true;
        // Any file stands in for SteamCMD and the server program, as nothing here runs them.
        config.steamcmd_path = std::env::current_exe().unwrap().to_string_lossy().into_owned();
        config.servers[2].folder = root.to_string_lossy().into_owned();
    }
    let exe = engine.server(2).unwrap().server_exe();
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    std::fs::write(&exe, "").unwrap();
    // Another server's update runs, so these wait in the queue.
    engine.live()[0].state = State::Updating;
    let update = || {
        let accepted = server_request(&engine, 2, "POST", "update", Value::Null, 202);
        assert_eq!(accepted["status"], "queued", "{accepted}");
        accepted["updateId"]
            .as_str()
            .expect("each accepted update has its own id")
            .to_owned()
    };
    let first = update();
    // Its turn binds it to the job that runs then, which ends well.
    let bound = engine.take_waiters("server-2");
    assert_eq!(bound.len(), 1);
    bound[0].send(true).unwrap();
    let path = format!("/api/v1/servers/{}", web::api_id(&engine.config().servers, 2));
    let details = || {
        *lock(&engine.tool_limits) = Default::default();
        request(&engine, "GET", &path, Value::Null)["body"].clone()
    };
    let ours = |id: &str| {
        details()["updates"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|update| update["id"] == id)
            .cloned()
            .unwrap_or(Value::Null)
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    while ours(&first)["finishedAt"].is_null() && Instant::now() < deadline {
        std::thread::yield_now();
    }
    // A second, distinct update is asked for and starts.
    let second = update();
    assert_ne!(first, second);
    // Kept while it runs, as a dropped one counts as an update that didn't finish.
    let running = engine.take_waiters("server-2");
    assert_eq!(running.len(), 1);
    let (done, pending) = (ours(&first), ours(&second));
    assert_eq!(done["ok"], true, "{done}");
    assert!(done["finishedAt"].is_string());
    assert!(pending["finishedAt"].is_null() && pending["ok"].is_null(), "{pending}");
    assert_eq!(details()["lastUpdate"]["id"], second.as_str());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn hidden_servers_stay_out_of_backups_checks_and_text() {
    use std::io::Write;
    let engine = engine();
    let root = std::env::temp_dir().join(crate::config::new_id());
    {
        let mut config = engine.config();
        config.servers[2].folder = root.to_string_lossy().into_owned();
        config.servers[0].folder = config.servers[2].folder.clone();
    }
    let server = engine.server(2).unwrap();
    std::fs::create_dir_all(server.backups_dir()).unwrap();
    for (day, owner) in [(1, "server-0"), (2, "server-1"), (3, "server-2")] {
        let file = std::fs::File::create(server.backups_dir().join(format!("{}_0{day}.01.2026_00.00.00.zip", server.map))).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        zip.set_comment(format!("ArkServerHub backup v1 owner={owner}")).unwrap();
        zip.start_file("world.ark", zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(b"world").unwrap();
        zip.finish().unwrap();
    }
    let listed = server_request(&engine, 2, "GET", "backups", Value::Null, 200);
    let mut owners: Vec<_> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["owner"].as_str().unwrap().to_owned())
        .collect();
    owners.sort();
    assert_eq!(owners, ["different_server", "this_server"], "{listed}");
    for tail in ["health", "checks"] {
        let reply = server_request(&engine, 2, "GET", tail, Value::Null, 200);
        assert!(!reply.to_string().contains("shares its folder"), "{tail}: {reply}");
    }
    engine.live()[2].note("Port 7777 is taken by server 0");
    lock(&engine.events).push(&server, Alert::Failed, Some("server 0 holds the port"), AlertTone::Info);
    let log = server_request(&engine, 2, "GET", "log?lines=1", Value::Null, 200);
    assert!(log["lines"][0].as_str().unwrap().ends_with("taken by [hidden]"), "{log}");
    *lock(&engine.tool_limits) = Default::default();
    let events = request(&engine, "GET", "/ipc/events", Value::Null);
    assert_eq!(events["body"]["events"][0]["text"], "[hidden] holds the port");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_hidden_servers_archive_in_a_shared_backup_folder_stays_out_of_health_and_restore() {
    use std::io::Write;
    let engine = engine();
    let root = std::env::temp_dir().join(crate::config::new_id());
    {
        let mut config = engine.config();
        config.cli_allow_risky = true;
        for (index, name) in [(0, "hidden"), (2, "visible")] {
            config.servers[index].folder = root.join(name).to_string_lossy().into_owned();
            config.servers[index].backup_dir = root.join("backups").to_string_lossy().into_owned();
        }
    }
    let server = engine.server(2).unwrap();
    let dir = server.backups_dir();
    assert_eq!(dir, engine.server(0).unwrap().backups_dir());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(server.saves_dir()).unwrap();
    let name = |day| format!("{}_0{day}.01.2026_00.00.00.zip", server.map);
    for (day, owner) in [(3, "server-2"), (5, "server-0")] {
        let mut zip = zip::ZipWriter::new(std::fs::File::create(dir.join(name(day))).unwrap());
        zip.set_comment(format!("ArkServerHub backup v1 owner={owner}")).unwrap();
        zip.start_file("world.ark", zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(b"world").unwrap();
        zip.finish().unwrap();
    }
    {
        // As the timed backup scan finds it.
        let mut live = engine.live();
        live[2].backup_target = Some((server.map.clone(), dir.clone()));
        live[2].newest_backup = Some(crate::backup::stamp_of(&dir.join(name(5))));
        live[2].next_backup = Some(Instant::now() + Duration::from_secs(3600));
    }
    let health = server_request(&engine, 2, "GET", "health", Value::Null, 200);
    assert_eq!(
        health["newestBackup"],
        crate::backup::stamp_of(&dir.join(name(3))).unwrap().to_rfc3339(),
        "{health}"
    );
    // Planned from the hidden server's archive, so it would tell when that was made.
    assert!(health["nextBackup"].is_null(), "{health}");
    engine.live()[2].newest_backup = Some(crate::backup::stamp_of(&dir.join(name(3))));
    assert!(
        server_request(&engine, 2, "GET", "health", Value::Null, 200)["nextBackup"].is_null(),
        "the newest archive is still the hidden one"
    );
    let id = web::api_id(&engine.config().servers, 2);
    let reply = server_request(
        &engine,
        2,
        "POST",
        &format!("backups/{}/restore", name(5)),
        json!({ "confirm": id }),
        404,
    );
    assert_eq!(reply["error"], "backup_not_found", "{reply}");
    // Its own is the newest now, but the next backup may still have been planned from the hidden one's archive.
    std::fs::remove_file(dir.join(name(5))).unwrap();
    engine.live()[2].newest_backup = Some(Some(chrono::Local::now()));
    assert!(
        server_request(&engine, 2, "GET", "health", Value::Null, 200)["nextBackup"].is_null(),
        "the folder is still shared with a server it can't see"
    );
    // Once no hidden server shares the folder, it is shown.
    engine.config().servers[0].backup_dir = root.join("other").to_string_lossy().into_owned();
    #[cfg(target_os = "linux")]
    std::fs::create_dir_all(engine.config().servers[0].backups_dir()).unwrap();
    assert!(
        server_request(&engine, 2, "GET", "health", Value::Null, 200)["nextBackup"].is_string(),
        "planned after a backup it sees"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_tool_restore_asks_for_access_again_under_its_reservation() {
    let engine = engine();
    let root = std::env::temp_dir().join(crate::config::new_id());
    engine.config().servers[2].folder = root.to_string_lossy().into_owned();
    let server = engine.server(2).unwrap();
    std::fs::create_dir_all(server.backups_dir()).unwrap();
    std::fs::create_dir_all(server.saves_dir()).unwrap();
    let reserve = || engine.reserve_tool_restore("server-2").err();
    assert_eq!(reserve().as_deref(), Some(NO_LONGER_ALLOWED), "risky actions are off");
    engine.config().cli_allow_risky = true;
    assert_eq!(reserve(), None);
    engine.config().servers[2].tool_access = 1;
    assert_eq!(reserve().as_deref(), Some(NO_LONGER_ALLOWED), "set to Watch only meanwhile");
    engine.config().servers[2].tool_access = CONTROL;
    engine.config().cli_enabled = false;
    assert_eq!(reserve().as_deref(), Some(NO_LONGER_ALLOWED), "access turned off meanwhile");
    assert_eq!(engine.live()[2].state, State::Stopped);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn restore_reservation_refuses_a_shared_save_tree_without_naming_the_peer() {
    let engine = engine();
    let folder = std::env::temp_dir().join(crate::config::new_id());
    {
        let mut config = engine.config();
        config.cli_allow_risky = true;
        config.servers[0].folder = folder.to_string_lossy().into_owned();
        config.servers[2].folder = config.servers[0].folder.clone();
    }
    let id = web::api_id(&engine.config().servers, 2);
    let path = format!("/api/v1/servers/{id}/backups/backup.zip/restore");
    let reply = request(&engine, "POST", &path, json!({ "confirm": id }));
    assert_eq!(reply["status"], 403, "{reply}");
    assert_eq!(reply["body"]["error"], "affects_hidden_server");
    assert!(!reply.to_string().contains("server 0"));
}

#[test]
fn log_and_health_report_sanitised_engine_state() {
    let engine = engine();
    {
        let mut config = engine.config();
        config.servers[1].rcon_password = "fixture-password".into();
    }
    {
        let mut live = engine.live();
        live[1].note("older line");
        live[1].note("line with fixture-password");
    }
    let id = web::api_id(&engine.config().servers, 1);
    let path = format!("/api/v1/servers/{id}");
    let log = request(&engine, "GET", &format!("{path}/log?lines=1"), Value::Null);
    assert_eq!(log["status"], 200);
    assert_eq!(log["body"]["lines"].as_array().unwrap().len(), 1);
    assert!(log["body"]["lines"][0].as_str().unwrap().ends_with("line with [hidden]"));
    engine.fail(Some(1), "simulated failure");
    let health = request(&engine, "GET", &format!("{path}/health"), Value::Null);
    assert_eq!(health["status"], 200, "{health}");
    assert_eq!(health["body"]["state"], "Stopped");
    assert!(health["body"]["job"].is_null());
    assert_eq!(health["body"]["lastFailure"]["text"], "simulated failure");
    let events = request(&engine, "GET", "/ipc/events", Value::Null);
    assert_eq!(events["body"]["events"][0]["kind"], "failed");
}

#[test]
fn client_notices_stop_after_256_names_in_a_run() {
    let engine = engine();
    let (now, cycle) = (Instant::now(), lock(&engine.tools).cycle);
    for i in 0..300 {
        note_client(&engine, &format!("Client {i}"), now, cycle);
    }
    let tools = lock(&engine.tools);
    assert_eq!(tools.notices, CLIENT_NOTICES);
    assert_eq!(tools.seen.len(), CLIENT_NAMES);
    assert_eq!(tools.last_request.as_ref().unwrap().1, "Client 299", "still let in and counted");
}

#[test]
fn rate_limits_are_per_hub_and_hello_stays_available() {
    let now = Instant::now();
    let mut limits = RateLimits::default();
    for _ in 0..20 {
        assert!(limits.take(true, now));
    }
    assert!(!limits.take(true, now + Duration::from_secs(59)));
    assert!(limits.take(true, now + Duration::from_secs(60)));
    let engine = engine();
    for _ in 0..10 {
        assert!(lock(&engine.tool_limits).take(false, now));
    }
    let reply = request(&engine, "GET", "/api/v1/servers", Value::Null);
    assert_eq!(reply["status"], 429);
    assert_eq!(reply["body"]["error"], "rate_limited");
    let hello = request(&engine, "GET", "/ipc/hello", Value::Null);
    assert_eq!(hello["status"], 200);
    assert_eq!(hello["body"]["servers"], 2);
    assert_eq!(hello["body"]["controlServers"], 1);
}

#[test]
fn refused_remote_changes_are_noted_without_filling_the_record() {
    let engine = engine();
    let endpoint = engine.config().servers[0].endpoint.clone();
    let change = |who: &str| RemoteChange {
        who: who.into(),
        via: "Discord",
        action: "kill".into(),
        server: Some(("Island".into(), endpoint.clone())),
    };
    let recent = || {
        lock(&engine.tools)
            .recent
            .iter()
            .map(|event| event.text.clone())
            .collect::<Vec<_>>()
    };
    for _ in 0..50 {
        change("user 1").answered(&engine, 400, "not_allowed");
    }
    assert_eq!(recent(), ["Island / Refused kill (not_allowed) from user 1 through Discord"]);
    // What went through is always noted, and says what was left out before it.
    change("user 2").answered(&engine, 200, "");
    assert_eq!(
        recent()[0],
        "Island / Accepted kill from user 2 through Discord. 49 more refusals before this were left out"
    );
    for user in 100..200 {
        change(&format!("user {user}")).answered(&engine, 400, "not_allowed");
    }
    assert_eq!(recent().len(), 21, "at most 20 refusals a minute, whoever sends them");
    // A reason that isn't one of the app's own codes never reaches the record.
    lock(&engine.tool_limits).refused.clear();
    change("user 3").answered(&engine, 409, "wrong password hunter2");
    assert!(recent()[0].contains("Refused kill (409) from user 3"), "{}", recent()[0]);
    let console = engine.live()[0].log.iter().cloned().collect::<Vec<_>>().join("\n");
    assert!(console.contains("Accepted kill from user 2"), "{console}");
}

#[test]
fn a_console_command_sent_over_and_over_is_noted_once_a_minute_and_counted() {
    let engine = engine();
    let endpoint = engine.config().servers[0].endpoint.clone();
    let change = |who: &str, action: &str| RemoteChange {
        who: who.into(),
        via: "the web",
        action: action.into(),
        server: Some(("Island".into(), endpoint.clone())),
    };
    let recent = || {
        lock(&engine.tools)
            .recent
            .iter()
            .map(|event| event.text.clone())
            .collect::<Vec<_>>()
    };
    // Refusals at their own limit don't keep out what was sent.
    for user in 0..25 {
        change(&format!("key {user}"), "kill").answered(&engine, 403, "watch_only");
    }
    for _ in 0..50 {
        change("key a", "rcon").answered(&engine, 200, "");
    }
    change("key b", "rcon").answered(&engine, 200, "");
    assert_eq!(recent().len(), 22);
    assert!(recent()[1].starts_with("Island / Accepted rcon from key a through the web. 5 more refusals"));
    assert_eq!(
        recent()[0],
        "Island / Accepted rcon from key b through the web. 49 more accepted rcon before this were left out"
    );
    lock(&engine.tool_limits)
        .sent
        .iter_mut()
        .for_each(|(_, at)| *at -= Duration::from_secs(61));
    change("key a", "rcon").answered(&engine, 200, "");
    assert_eq!(recent()[0], "Island / Accepted rcon from key a through the web");
    // Every other change is noted each time.
    for _ in 0..3 {
        change("key a", "stop").answered(&engine, 200, "");
    }
    assert_eq!(recent().iter().filter(|line| line.contains("Accepted stop")).count(), 3);
}

#[test]
fn a_reply_of_several_lines_keeps_them_and_loses_its_secrets() {
    let clean = Redactor::new(vec!["pass_word".into()]);
    assert_eq!(clean.lines("0. Bob\r\n1.\tpass_word\u{7}\n"), "0. Bob\n1. [hidden]");
}

#[test]
fn connected_tools_are_recent_admitted_names_and_refusal_floods_are_noted_once() {
    let engine = engine();
    let now = Instant::now();
    for _ in 0..10 {
        assert!(lock(&engine.tool_limits).take(false, now));
    }
    for _ in 0..5 {
        assert_eq!(request(&engine, "GET", "/api/v1/servers", Value::Null)["status"], 429);
    }
    {
        let tools = lock(&engine.tools);
        assert!(
            tools.clients.is_empty() && tools.seen.is_empty(),
            "a refused flood isn't a connected tool"
        );
        assert_eq!(tools.recent.len(), 1, "one activity entry per burst");
    }
    assert_eq!(request(&engine, "GET", "/ipc/hello", Value::Null)["status"], 200);
    assert_eq!(
        lock(&engine.tools).clients,
        ["Test client"],
        "still counted once its request is done"
    );
    let seen = engine.tools_seen.load(Ordering::Relaxed);
    forget_idle_clients(&engine, Instant::now() + CLIENT_SEEN);
    assert!(lock(&engine.tools).clients.is_empty());
    assert!(
        engine.tools_seen.load(Ordering::Relaxed) > seen,
        "the title bar redraws when the count drops"
    );
    let cycle = lock(&engine.tools).cycle;
    for n in 0..40 {
        note_client(&engine, &format!("client {n}"), now, cycle);
    }
    let tools = lock(&engine.tools);
    assert_eq!(tools.seen.len(), CLIENT_NAMES);
    assert_eq!(tools.seen.front().unwrap().0, "client 8");
}

#[cfg(windows)]
#[test]
fn turning_access_off_forgets_recent_clients() {
    let engine = engine();
    let now = Instant::now();
    windows::set_state(&engine, crate::engine::ToolsState::Listening);
    let cycle = lock(&engine.tools).cycle;
    note_client(&engine, "Test client", now, cycle);
    windows::set_state(&engine, crate::engine::ToolsState::Off);
    windows::set_state(&engine, crate::engine::ToolsState::Listening);
    forget_idle_clients(&engine, now);
    let tools = lock(&engine.tools);
    assert!(
        tools.clients.is_empty() && tools.seen.is_empty(),
        "a client from before access was off isn't connected"
    );
}

#[test]
fn events_filter_hidden_and_chat_and_resume_a_cursor() {
    let engine = engine();
    let [hidden, visible] = std::array::from_fn(|i| engine.config().servers[i].clone());
    let id = web::api_id(&engine.config().servers, 1);
    {
        let mut ring = lock(&engine.events);
        ring.push(&hidden, Alert::Stopped, Some("hidden"), AlertTone::Info);
        ring.push(&visible, Alert::Running, Some("up"), AlertTone::Info);
        ring.push(&visible, Alert::Chat, Some("unsafe chat"), AlertTone::Info);
        ring.push(&visible, Alert::AdminCommands, Some("unsafe command"), AlertTone::Info);
        ring.push(&visible, Alert::Players, Some("joined"), AlertTone::Join);
    }
    let first = feed(&engine, &format!("limit=1&server={id}"), false).unwrap();
    assert_eq!(first["events"].as_array().unwrap().len(), 1);
    assert_eq!(first["events"][0]["serverId"], id);
    assert_eq!(first["events"][0]["kind"], "running");
    assert_eq!(first["events"][0]["seq"], 2);
    let cursor = first["cursor"].as_str().unwrap();
    let second = feed(&engine, &format!("since={cursor}"), false).unwrap();
    assert_eq!(second["events"].as_array().unwrap().len(), 1);
    assert_eq!(second["events"][0]["seq"], 3);
    assert_eq!(second["missed"], false);
    for _ in 0..EventRing::KEPT {
        lock(&engine.events).push(&visible, Alert::Stopped, None, AlertTone::Info);
    }
    assert_eq!(feed(&engine, &format!("since={cursor}"), false).unwrap()["missed"], true);
    assert_eq!(feed(&engine, "since=0.1", false).unwrap()["missed"], true);
    assert!(feed(&engine, &format!("server={}", web::api_id(&engine.config().servers, 0)), false).is_err());
}

#[test]
fn sanitises_untrusted_values_and_caps_characters() {
    let redactor = Redactor::new(vec!["secret".into()]);
    let mut fields = json!({
        "name": format!("\u{202e}\u{200d}\x00se\u{2068}cret{}", "界".repeat(80)),
        "lines": ["TheIsland_WP?listen?ServerAdminPassword=another -NoBattlEye", &"界".repeat(532), "private secret\u{feff}"],
    });
    redactor.reply(&Redactor::new(vec![]), &mut fields, "");
    let name = fields["name"].as_str().unwrap();
    assert_eq!(name.chars().count(), 64);
    assert!(name.starts_with("[hidden]"));
    // Text shaped like a launch line is left as it is: the app's own launch note hides its passwords where it is made.
    assert_eq!(fields["lines"][0], "TheIsland_WP?listen?ServerAdminPassword=another -NoBattlEye");
    assert_eq!(fields["lines"][1].as_str().unwrap().chars().count(), 512);
    assert_eq!(fields["lines"][2], "private [hidden]");
}

#[test]
fn redacts_known_secrets_whole_and_short_ones_as_words() {
    let redactor = Redactor::new(vec!["my secret pass".into(), "ab".into()]);
    let mut fields = json!({ "lines": [
        "Set ServerAdminPassword=my secret pass now",
        "TheIsland_WP?listen?ServerPassword=my secret pass?Port=7777 -NoBattlEye",
        "ab cab abc ab.",
    ]});
    redactor.reply(&Redactor::new(vec![]), &mut fields, "");
    assert_eq!(fields["lines"][0], "Set ServerAdminPassword=[hidden] now");
    assert_eq!(
        fields["lines"][1],
        "TheIsland_WP?listen?ServerPassword=[hidden]?Port=7777 -NoBattlEye"
    );
    assert_eq!(fields["lines"][2], "[hidden] cab abc [hidden].");
    assert_eq!(Redactor::new(vec!["Bob".into()]).text("Bobcat met Bob", 64), "Bobcat met [hidden]");
}

#[test]
fn secrets_are_hidden_whole_before_hidden_names_and_launch_shaped_text_is_kept() {
    let engine = engine();
    {
        let mut config = engine.config();
        config.servers[0].name = "Pass".into();
        config.servers[2].server_password = "MyPass123".into();
    }
    engine.live()[2].note("joined with MyPass123");
    engine.live()[2].note("chat: try ?SERVERPASSWORD=guess  please");
    let log = server_request(&engine, 2, "GET", "log?lines=2", Value::Null, 200);
    assert!(log["lines"][0].as_str().unwrap().ends_with("joined with [hidden]"), "{log}");
    assert!(
        log["lines"][1]
            .as_str()
            .unwrap()
            .ends_with("chat: try ?SERVERPASSWORD=guess  please"),
        "not a launch line: {log}"
    );
}

#[test]
fn legacy_v1_is_left_to_its_existing_dispatch() {
    let engine = engine();
    for plain in [true, false] {
        for (method, path) in [("GET", "/api/v1/status"), ("POST", "/api/v1/servers/server-1/stop")] {
            assert!(crate::host::api::serve(&engine, method, path, "", None, plain, None).is_none());
        }
    }
    let reply = request(&engine, "GET", "/api/v1/status", Value::Null);
    assert_eq!(reply["status"], 200);
    assert_eq!(reply["body"]["apiVersion"], "v2");
}

#[test]
fn only_ipc_calls_the_unauthenticated_web_dispatch() {
    fn inspect(dir: &Path, call: &str, callers: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                inspect(&path, call, callers);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let count = std::fs::read_to_string(&path).unwrap().matches(call).count();
                callers.extend((0..count).map(|_| path.file_name().unwrap().to_string_lossy().into_owned()));
            }
        }
    }
    let mut callers = Vec::new();
    inspect(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &["web::", "dispatch"].concat(),
        &mut callers,
    );
    assert_eq!(callers, ["ipc.rs"]);
}

#[test]
fn typed_times_and_ids_are_never_rewritten_as_prose() {
    let at = "2026-11-26T10:00:00+11:00";
    let clean = Redactor::new(vec!["2026-11".into(), "26T10".into()]);
    let fields = [
        "finishedAt",
        "date",
        "installedBuildCheckedAt",
        "nextRestart",
        "nextBackup",
        "newestBackup",
        "updateId",
        "requestedAt",
        "fileName",
    ];
    let mut body = Value::Object(fields.iter().map(|field| (field.to_string(), json!(at))).collect());
    clean.reply(&Redactor::new(Vec::new()), &mut body, "");
    for field in fields {
        assert_eq!(body[field], at, "{field}");
    }
    let mut prose = json!({ "message": format!("Updated at {at}") });
    clean.reply(&Redactor::new(Vec::new()), &mut prose, "");
    assert_eq!(prose["message"], "Updated at [hidden]-[hidden]:00:00+11:00");
}

#[test]
fn a_tool_settings_read_measures_the_text_it_would_decode() {
    let engine = engine();
    let root = std::env::temp_dir().join(crate::config::new_id());
    engine.config().servers[2].folder = root.to_string_lossy().into_owned();
    let dir = engine.server(2).unwrap().ini_dir();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Game.ini"), "[/script/shootergame.shootergamemode]\r\nA=1\r\n").unwrap();
    let large = format!(
        "[/script/shootergame.shootergamemode]\r\nX={}\r\n",
        "x".repeat(crate::settings_file::MAX_INI_BYTES as usize)
    );
    // What waits for the next start is what a read shows, so its size is the one that counts.
    engine.config().servers[2].pending_files.push(["Game.ini".into(), large.clone()]);
    assert_eq!(
        server_request(&engine, 2, "GET", "settings?file=game", Value::Null, 413)["error"],
        "settings_too_large"
    );
    engine.config().servers[2].pending_files.clear();
    assert_eq!(
        server_request(&engine, 2, "GET", "settings?file=game", Value::Null, 200)["lines"][1],
        "A=1"
    );
    std::fs::write(dir.join("Game.ini"), large).unwrap();
    assert_eq!(
        server_request(&engine, 2, "GET", "settings?file=game", Value::Null, 413)["error"],
        "settings_too_large"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn a_request_let_in_before_listening_ended_never_adds_its_client_after() {
    let engine = engine();
    // Accepted while the pipe listened, then access went off before it was answered.
    windows::set_state(&engine, crate::engine::ToolsState::Listening);
    windows::set_state(&engine, crate::engine::ToolsState::Off);
    request(&engine, "GET", "/ipc/hello", Value::Null);
    {
        let tools = lock(&engine.tools);
        assert!(tools.seen.is_empty() && tools.clients.is_empty() && tools.last_request.is_none());
    }
    // One let in once listening began again is noted.
    windows::set_state(&engine, crate::engine::ToolsState::Listening);
    let peer = Peer {
        cycle: lock(&engine.tools).cycle,
        ..Peer::default()
    };
    let line =
        json!({ "v": 1, "method": "GET", "path": "/ipc/hello", "body": null, "source": "mcp", "client": "Test client" }).to_string() + "\n";
    answer(&engine, line.as_bytes(), &peer);
    assert_eq!(lock(&engine.tools).clients, ["Test client"]);
}

#[test]
fn invisible_only_client_name_is_rejected() {
    let engine = engine();
    let line = json!({
        "v": 1,
        "method": "GET",
        "path": "/ipc/hello",
        "body": null,
        "source": "cli",
        "client": "\u{200b}\u{202e}\u{feff}"
    })
    .to_string()
        + "\n";
    let reply: Value = serde_json::from_str(&answer(&engine, line.as_bytes(), &Peer::default())).unwrap();
    assert_eq!(reply["status"], 400);
    assert_eq!(reply["body"]["error"], "invalid_request");
}

#[test]
fn administrator_host_api_replies_bypass_prose_redaction() {
    assert!(!should_redact_reply(true, "/api/host/1/profiles/server-2/ini"));
    assert!(!should_redact_reply(true, "/api/host/1/profiles/server-2/edit"));
    assert!(should_redact_reply(false, "/api/host/1/profiles/server-2/ini"));
    assert!(should_redact_reply(true, "/api/v1/servers"));
}

#[cfg(windows)]
#[test]
fn windows_pipe_uses_least_privilege_dacl_and_enforces_integrity_boundary() {
    let sid = "S-1-5-21-100-200-300-1001";
    let medium = windows::locked_sddl(sid, 0x2000);
    let high = windows::locked_sddl(sid, 0x3000);
    let system = windows::locked_sddl(sid, 0x4000);
    for sddl in [&medium, &high, &system] {
        assert!(sddl.contains("0x0012019b"), "{sddl}");
        assert!(sddl.contains("(A;;RC;;;OW)"), "{sddl}");
        assert!(
            !sddl.contains("GA") && !sddl.contains("FA") && !sddl.contains("WD") && !sddl.contains("WO"),
            "{sddl}"
        );
    }
    assert!(medium.ends_with("S:(ML;;NW;;;ME)"), "{medium}");
    assert!(high.ends_with("S:(ML;;NW;;;HI)"), "{high}");
    assert!(system.ends_with("S:(ML;;NW;;;SI)"), "{system}");

    // High-IL Hub rejects Medium-IL and unknown clients; accepts High-IL and System-IL.
    assert!(!windows::integrity_allowed(0x3000, Some(0x2000)));
    assert!(!windows::integrity_allowed(0x3000, None));
    assert!(windows::integrity_allowed(0x3000, Some(0x3000)));
    assert!(windows::integrity_allowed(0x3000, Some(0x4000)));
    // Medium-IL Hub accepts Medium-IL and High-IL; rejects Low-IL and unknown.
    assert!(windows::integrity_allowed(0x2000, Some(0x2000)));
    assert!(windows::integrity_allowed(0x2000, Some(0x3000)));
    assert!(!windows::integrity_allowed(0x2000, Some(0x1000)));
    assert!(!windows::integrity_allowed(0x2000, None));

    assert!(windows::current_integrity_level().unwrap() >= 0x2000);
    windows::test_pipe_round_trip_and_dacl_hardening();
}

#[cfg(target_os = "linux")]
#[test]
fn host_api_409_conflicts_preserve_multiline_and_long_values_over_unix_socket() {
    let engine = engine();
    let root = crate::paths::TestDir::new("ipc-host-409");
    let long_name = format!("LongServerName-{}", "x".repeat(70));
    {
        let mut config = engine.config();
        config.no_save = true;
        config.servers[2].folder = root.to_string_lossy().into_owned();
        config.servers[2].name = long_name.clone();
    }
    let dir = engine.server(2).unwrap().ini_dir();
    std::fs::create_dir_all(&dir).unwrap();
    let long_line = format!("ConfigOverrideItemCraftingCosts={}", "a".repeat(600));
    let original = format!("[ServerSettings]\r\nServerAdminPassword=fixture-keep-private\r\nXPMultiplier=1\r\n{long_line}\r\n");
    std::fs::write(dir.join("GameUserSettings.ini"), &original).unwrap();

    let admin = Peer {
        pid: std::process::id(),
        unix: Some(unix::Credentials {
            uid: 0,
            gid: 0,
            groups: Vec::new(),
            administrator: true,
        }),
        ..Peer::default()
    };
    let ask = |method: &str, path: &str, body: Value| -> Value {
        let line = json!({
            "v": 1,
            "method": method,
            "path": path,
            "body": body,
            "source": "cli",
            "client": "conflict test"
        })
        .to_string()
            + "\n";
        serde_json::from_str(&answer(&engine, line.as_bytes(), &admin)).unwrap()
    };

    let caps = ask("GET", "/api/host/capabilities", Value::Null);
    assert_eq!(caps["status"], 200, "{caps}");
    let host_id = caps["body"]["hostId"].as_str().unwrap().to_owned();

    // INI 409 conflict must preserve newlines and >512-char content while keeping passwords redacted.
    let stale_rev = "0".repeat(64);
    let ini_reply = ask(
        "POST",
        "/api/host/1/profiles/server-2/ini",
        json!({
            "hostId": host_id,
            "requestId": crate::config::new_id(),
            "file": "gus",
            "baseRevision": stale_rev,
            "content": "[ServerSettings]\r\nXPMultiplier=2\r\n",
        }),
    );
    assert_eq!(ini_reply["status"], 409, "{ini_reply}");
    assert_eq!(ini_reply["body"]["error"], "revision_conflict");
    let theirs = ini_reply["body"]["iniFiles"][0]["content"].as_str().unwrap();
    assert!(theirs.contains("\r\n"), "newlines must not be stripped: {theirs:?}");
    assert!(theirs.len() > 512, "INI content must not be truncated to 512 chars");
    assert!(theirs.contains(&long_line), "long INI line must remain intact");
    assert!(!theirs.contains("fixture-keep-private"), "Host API must still redact secrets");

    // Profile edit 409 conflict must preserve >64-char name without prose truncation.
    let edit_reply = ask(
        "POST",
        "/api/host/1/profiles/server-2/edit",
        json!({
            "hostId": host_id,
            "requestId": crate::config::new_id(),
            "revisions": {
                "identity_and_network": {
                    "baseRevision": stale_rev,
                    "fields": {
                        "name": { "base": "old name", "value": "new name" }
                    }
                }
            }
        }),
    );
    assert_eq!(edit_reply["status"], 409, "{edit_reply}");
    assert_eq!(edit_reply["body"]["error"], "revision_conflict");
    let current_name = edit_reply["body"]["groups"][0]["fields"][0]["current"].as_str().unwrap();
    assert_eq!(current_name, long_name);
}
