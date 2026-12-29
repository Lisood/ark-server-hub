//! Contract tests for the folder, facts, checks, countdown, player history, Server API, app settings and import
//! routes.

use std::{path::Path, sync::Arc, time::Duration};

use serde_json::{json, Value};

use super::super::{HostApi, Reply};
use crate::{
    checks,
    config::{Config, HistoryEntry, Server},
    engine::{Engine, State},
    host::{TestClock, TestRandom},
    paths::own_dir,
};

const AUTH: &str = "Bearer synthetic-host-admin";
const OTHER: &str = "Bearer synthetic-host-admin-two";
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

fn with_api(servers: Vec<Server>, test: impl FnOnce(&HostApi<'_>, &Arc<Engine>, &Path)) {
    let dir = own_dir("host-admin-api");
    let clock = Arc::new(TestClock::new(5_000));
    let random = TestRandom::new(41);
    let api = HostApi::open_with_key(&dir, HOST_ID.into(), b"host-admin-fixture", &clock, &random, 8).unwrap();
    let engine = Engine::new(
        Config {
            servers,
            no_save: true,
            countdown_broadcast: false,
            countdown_chat: false,
            skip_countdown_if_empty: false,
            ..Config::default()
        },
        false,
    );
    test(&api, &engine, &dir);
}

fn get(api: &HostApi<'_>, engine: &Arc<Engine>, path: &str) -> Reply {
    api.dispatch(engine, "GET", &format!("{BASE}{path}"), "", AUTH, None)
}

fn post(api: &HostApi<'_>, engine: &Arc<Engine>, path: &str, body: Value) -> Reply {
    post_as(api, engine, path, body, AUTH)
}

fn post_as(api: &HostApi<'_>, engine: &Arc<Engine>, path: &str, body: Value, auth: &str) -> Reply {
    api.dispatch(engine, "POST", &format!("{BASE}{path}"), &body.to_string(), auth, None)
}

fn expect(reply: Reply, status: &str) -> Value {
    assert_eq!(reply.0, status, "{}", reply.1);
    reply.1
}

fn expect_error(reply: Reply, status: &str, code: &str) -> Value {
    let body = expect(reply, status);
    assert_eq!(body["error"], code, "{body}");
    assert!(body["message"].is_string());
    assert!(body["fields"].is_array());
    body
}

fn pct(text: &str) -> String {
    text.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                (byte as char).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

fn wait_until(mut ready: impl FnMut() -> bool) {
    for _ in 0..1200 {
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("condition not reached");
}

#[test]
fn new_routes_are_advertised_and_carry_the_documented_permission_sets() {
    with_api(Vec::new(), |api, engine, _| {
        let caps = expect(api.dispatch(engine, "GET", "/api/host/capabilities", "", AUTH, None), "200 OK");
        for op in [
            "folders",
            "hostFacts",
            "appSettings",
            "appSettingsEdit",
            "checks",
            "cancelCountdown",
            "playerHistory",
            "serverStats",
            "serverApi",
            "serverApiInstall",
            "serverApiRemove",
            "profileImport",
            "profileImportFiles",
            "profileImportFound",
        ] {
            assert_eq!(caps["operations"][op], 1, "{op}: {caps}");
        }
    });
    #[cfg(target_os = "linux")]
    {
        use super::super::{operators::Set, Route};
        for (method, path, set) in [
            ("GET", "/api/host/1/folders", Set::Host),
            ("GET", "/api/host/1/facts", Set::Read),
            ("GET", "/api/host/1/settings", Set::Read),
            ("POST", "/api/host/1/settings/edit", Set::Configure),
            ("GET", "/api/host/1/profiles/a/checks", Set::Read),
            ("POST", "/api/host/1/profiles/a/countdown/cancel", Set::Operate),
            ("GET", "/api/host/1/profiles/a/players/history", Set::Read),
            ("GET", "/api/host/1/profiles/a/stats/live", Set::Read),
            ("GET", "/api/host/1/profiles/a/stats/30d", Set::Read),
            ("GET", "/api/host/1/profiles/a/server-api", Set::Read),
            ("POST", "/api/host/1/profiles/a/server-api/install", Set::Host),
            ("POST", "/api/host/1/profiles/a/server-api/remove/preview", Set::Host),
            ("POST", "/api/host/1/profiles/a/server-api/remove/execute", Set::Host),
            ("POST", "/api/host/1/profiles/import/preview", Set::Host),
            ("POST", "/api/host/1/profiles/import/execute", Set::Host),
            ("POST", "/api/host/1/profiles/a/import-files/preview", Set::Host),
            ("POST", "/api/host/1/profiles/a/import-files/execute", Set::Host),
        ] {
            let route = Route::parse(method, path).expect(path);
            assert!(route.permission() == Some(set), "{method} {path}");
        }
    }
}

#[test]
fn folders_list_roots_then_sorted_subfolders_and_refuse_parent_components_before_the_disk() {
    let root = own_dir("host-admin-folders");
    std::fs::create_dir_all(root.join("b-folder")).unwrap();
    std::fs::create_dir_all(root.join("A-folder")).unwrap();
    std::fs::write(root.join("a-file.txt"), b"x").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root.join("b-folder"), root.join("c-link")).unwrap();
        std::os::unix::fs::symlink(root.join("a-file.txt"), root.join("d-file-link")).unwrap();
    }
    let server = installed(&root, "alpha", "Alpha");
    with_api(vec![server], |api, engine, _| {
        let start = expect(get(api, engine, "/folders"), "200 OK");
        assert!(!start["roots"].as_array().unwrap().is_empty(), "{start}");
        assert!(
            start["places"].as_array().unwrap().iter().any(|p| p["name"] == "Alpha install"),
            "{start}"
        );

        let listed = expect(
            get(api, engine, &format!("/folders?path={}", pct(&root.to_string_lossy()))),
            "200 OK",
        );
        let names: Vec<&str> = listed["folders"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["name"].as_str().unwrap())
            .collect();
        #[cfg(unix)]
        assert_eq!(names, ["A-folder", "alpha", "b-folder", "c-link"], "{listed}");
        assert!(!names.contains(&"a-file.txt"));
        assert_eq!(listed["truncated"], false);
        assert_eq!(listed["readable"], true);
        assert_eq!(listed["writable"], true);
        assert!(listed["parent"].is_string());

        // Refused before anything is read, even where the folder exists.
        for bad in [
            format!("{}/b-folder/..", root.to_string_lossy()),
            format!("{}/b-folder%00", root.to_string_lossy()),
            "relative/path".to_owned(),
        ] {
            let path = if bad.contains("%00") {
                format!("/folders?path={}%00", pct(bad.trim_end_matches("%00")))
            } else {
                format!("/folders?path={}", pct(&bad))
            };
            let refused = expect_error(get(api, engine, &path), "400 Bad Request", "invalid_request");
            assert_eq!(refused["fields"], json!(["path"]), "{bad}");
        }
        expect_error(get(api, engine, "/folders?other=1"), "400 Bad Request", "invalid_request");
        expect_error(
            get(
                api,
                engine,
                &format!("/folders?path={}", pct(&root.join("a-file.txt").to_string_lossy())),
            ),
            "400 Bad Request",
            "invalid_request",
        );

        // A big folder is cut at the limit and says so.
        let many = root.join("many");
        for at in 0..=super::MAX_FOLDERS {
            std::fs::create_dir_all(many.join(format!("f{at:04}"))).unwrap();
        }
        let cut = expect(
            get(api, engine, &format!("/folders?path={}", pct(&many.to_string_lossy()))),
            "200 OK",
        );
        assert_eq!(cut["folders"].as_array().unwrap().len(), super::MAX_FOLDERS);
        assert_eq!(cut["truncated"], true);
    });
}

#[test]
fn host_facts_name_the_host_and_its_cores() {
    with_api(Vec::new(), |api, engine, _| {
        let facts = expect(get(api, engine, "/facts"), "200 OK");
        assert!(facts["hostName"].is_string());
        assert!(facts["addresses"].is_array());
        assert!(facts["cpuCores"].as_u64().unwrap() >= 1, "{facts}");
        assert_eq!(facts["cpus"].as_array().unwrap().len() as u64, facts["cpuCores"].as_u64().unwrap());
        assert_eq!(facts["hostId"], HOST_ID);
    });
}

#[test]
fn server_stats_are_profile_scoped_and_use_only_the_supported_ranges() {
    use crate::history::{Chart, Sample, ServerStats, RANGE_NAMES};

    let island = Server {
        endpoint: "island".into(),
        max_players: 42,
        rcon_password: "secret-rcon".into(),
        server_password: "secret-game".into(),
        webhook_url: "secret-webhook".into(),
        ..Server::default()
    };
    let cave = Server {
        endpoint: "cave".into(),
        ..Server::default()
    };
    with_api(vec![cave, island], |api, engine, dir| {
        engine.history.keep_at(dir.join("history.db"));
        let sample = |players| Sample {
            players,
            cpu: 12.5,
            memory: 4096,
        };
        engine.history.record(
            chrono::Utc::now().timestamp() - 60,
            &[("cave".into(), sample(99)), ("island".into(), sample(3))],
        );
        {
            let mut entries = engine.live();
            entries[1].state = State::Running;
            entries[1].cpu = 24.5;
            entries[1].memory = 1 << 30;
        }
        let startup = expect(get(api, engine, "/profiles/island/stats/startup"), "200 OK");
        assert_eq!(startup["profileId"], "island");
        assert!(startup["data"].as_array().is_some_and(|rows| !rows.is_empty()));
        assert!(!startup.to_string().contains("secret-"));
        let live = expect(get(api, engine, "/profiles/island/stats/live"), "200 OK");
        assert_eq!(live["profileId"], "island");
        assert!(!live.to_string().contains("secret-"));
        let stats: ServerStats = serde_json::from_value(live["data"].clone()).unwrap();
        assert!(stats.valid());
        assert_eq!((stats.capacity, stats.cpu, stats.memory), (42, 24.5, 1 << 30));
        for (index, kind) in RANGE_NAMES.iter().enumerate() {
            let body = expect(get(api, engine, &format!("/profiles/island/stats/{kind}")), "200 OK");
            assert_eq!(body["profileId"], "island");
            let chart: Chart = serde_json::from_value(body["data"].clone()).unwrap();
            assert!(chart.valid_for(index));
            assert_eq!(chart.latest, Some([3.0, 12.5, 4096.0]));
        }
        for kind in ["31d", "1h?points=500000", "live?password=true"] {
            expect_error(
                get(api, engine, &format!("/profiles/island/stats/{kind}")),
                "400 Bad Request",
                "invalid_request",
            );
        }
        for kind in ["live", "24h"] {
            expect_error(
                get(api, engine, &format!("/profiles/nobody/stats/{kind}")),
                "404 Not Found",
                "server_not_found",
            );
        }
    });
}

#[test]
fn server_stats_keep_live_reads_independent_and_recheck_the_profile_after_disk_io() {
    let server = Server {
        endpoint: "island".into(),
        ..Server::default()
    };
    with_api(vec![server], |api, engine, dir| {
        let path = dir.join("private-history.db");
        std::fs::write(&path, b"unreadable history").unwrap();
        engine.history.keep_at(path);
        let failure = expect_error(
            get(api, engine, "/profiles/island/stats/24h"),
            "503 Service Unavailable",
            "state_unavailable",
        );
        assert!(!failure.to_string().contains("private-history"));
        let weak = Arc::downgrade(engine);
        *crate::engine::lock(&engine.history.before_read) = Some(Box::new(move || {
            weak.upgrade().unwrap().config().servers.clear();
        }));
        expect(get(api, engine, "/profiles/island/stats/live"), "200 OK");
        expect_error(get(api, engine, "/profiles/island/stats/24h"), "404 Not Found", "server_not_found");
    });
}

#[test]
fn player_history_is_served_newest_first_in_utc() {
    let server = Server {
        name: "Island".into(),
        endpoint: "island".into(),
        history: Arc::new(vec![HistoryEntry {
            name: "Rex".into(),
            profile: "Rexy".into(),
            id: "0002".into(),
            first_seen: "2026-11-30 10:15".into(),
            last_seen: "not a time".into(),
            sessions: 3,
        }]),
        ..Server::default()
    };
    with_api(vec![server], |api, engine, _| {
        let history = expect(get(api, engine, "/profiles/island/players/history"), "200 OK");
        let player = &history["players"][0];
        assert_eq!(player["id"], "0002");
        assert_eq!(player["name"], "Rex");
        assert_eq!(player["sessions"], 3);
        assert!(player["firstSeen"].as_str().unwrap().ends_with('Z'), "{player}");
        assert_eq!(player["lastSeen"], Value::Null);
        expect_error(
            get(api, engine, "/profiles/nobody/players/history"),
            "404 Not Found",
            "server_not_found",
        );
    });
}

#[test]
fn countdown_cancel_calls_off_any_countdown_once_per_request_id() {
    let root = own_dir("host-admin-countdown");
    let server = installed(&root, "alpha", "Alpha");
    with_api(vec![server], |api, engine, _| {
        let path = "/profiles/alpha/countdown/cancel";
        let none = expect(
            post(api, engine, path, json!({"hostId": HOST_ID, "requestId": "cancel-none"})),
            "200 OK",
        );
        assert_eq!(none["result"], "none");
        assert!(none["jobId"].is_string(), "{none}");

        // A countdown another caller started, here a stop with minutes.
        engine.live()[0].state = State::Running;
        expect(
            post_as(
                api,
                engine,
                "/profiles/alpha/stop",
                json!({"hostId": HOST_ID, "requestId": "stop-1", "minutes": 5}),
                OTHER,
            ),
            "202 Accepted",
        );
        wait_until(|| engine.live()[0].in_countdown || engine.live()[0].countdown.is_some());
        let cancelled = expect(
            post(api, engine, path, json!({"hostId": HOST_ID, "requestId": "cancel-1"})),
            "200 OK",
        );
        assert_eq!(cancelled["result"], "cancelled", "{cancelled}");
        // The same request again answers the same, and nothing more is done.
        let again = expect(
            post(api, engine, path, json!({"hostId": HOST_ID, "requestId": "cancel-1"})),
            "200 OK",
        );
        assert_eq!(again["result"], "cancelled");
        assert_eq!(again["jobId"], cancelled["jobId"]);
        // The same id with another body is refused.
        expect_error(
            post(
                api,
                engine,
                "/profiles/nobody/countdown/cancel",
                json!({"hostId": HOST_ID, "requestId": "cancel-1"}),
            ),
            "409 Conflict",
            "request_id_reused",
        );
        expect_error(
            post(
                api,
                engine,
                "/profiles/nobody/countdown/cancel",
                json!({"hostId": HOST_ID, "requestId": "cancel-2"}),
            ),
            "404 Not Found",
            "server_not_found",
        );
    });
}

#[test]
fn legacy_credentials_cannot_use_host_fixes_or_change_access_controls() {
    use super::super::Authentication;
    let root = own_dir("host-admin-legacy-denials");
    let mut server = installed(&root, "alpha", "Alpha");
    server.tool_access = 1;
    with_api(vec![server], |api, engine, _| {
        let denied = |path: &str, body: Value| {
            let reply = api.dispatch_authenticated(
                engine,
                "POST",
                &format!("{BASE}{path}"),
                &body.to_string(),
                Authentication::Legacy(AUTH),
                None,
            );
            expect_error(reply, "403 Forbidden", "permission_required");
        };
        for (id, fix) in [
            ("setup", checks::Fix::SetupSteamCmd),
            ("install", checks::Fix::Install("alpha".into())),
        ] {
            engine.set_check_issues_for_test(vec![checks::Issue {
                id: id.into(),
                level: checks::Level::Problem,
                text: "Install".into(),
                fix: Some(fix),
                servers: vec![0],
                peers: Vec::new(),
            }]);
            denied(
                &format!("/profiles/alpha/checks/{id}/fix"),
                json!({"hostId": HOST_ID, "requestId": id}),
            );
        }
        for (field, base, value) in [("tool_access", json!(1), json!(2)), ("firewall_rule", json!(true), json!(false))] {
            denied(
                "/profiles/alpha/edit",
                json!({"hostId": HOST_ID, "requestId": field, "revisions": {"identity_and_network": {
                    "baseRevision": "unused", "fields": {field: {"base": base, "value": value}}
                }}}),
            );
        }
        assert_eq!(engine.config().servers[0].tool_access, 1);
        assert!(engine.config().servers[0].firewall_rule);
    });
}

#[cfg(target_os = "linux")]
#[test]
fn password_fixes_need_both_permissions_and_access_controls_need_host() {
    use super::super::{
        operators::{self, Set},
        Authentication,
    };
    let root = own_dir("host-admin-fix-grants");
    let mut server = installed(&root, "alpha", "Alpha");
    server.rcon_password.clear();
    with_api(vec![server], |api, engine, dir| {
        let now = chrono::Utc::now();
        let key = |id: &str, sets: Vec<Set>| {
            let (_, token) = operators::mint(dir, id.into(), sets, 7, id.into(), now).unwrap();
            operators::authenticate(dir, Some(&format!("Bearer {token}")), now).unwrap()
        };
        let configure = key("configure", vec![Set::Read, Set::Configure]);
        let credentials = key("credentials", vec![Set::Read, Set::Credentials]);
        let both = key("both", vec![Set::Read, Set::Credentials, Set::Configure]);
        let host = key("host", vec![Set::Read, Set::Configure, Set::Host]);
        let send = |path: &str, body: Value, key: &operators::Key| {
            api.dispatch_authenticated(
                engine,
                "POST",
                &format!("{BASE}{path}"),
                &body.to_string(),
                Authentication::Operator(key),
                None,
            )
        };
        engine.set_check_issues_for_test(vec![checks::Issue {
            id: "password".into(),
            level: checks::Level::Problem,
            text: "Missing password".into(),
            fix: Some(checks::Fix::NewPassword("alpha".into())),
            servers: vec![0],
            peers: Vec::new(),
        }]);
        let fix = |key| {
            send(
                "/profiles/alpha/checks/password/fix",
                json!({"hostId": HOST_ID, "requestId": "password"}),
                key,
            )
        };
        for denied in [&configure, &credentials, &host] {
            expect_error(fix(denied), "403 Forbidden", "permission_required");
            assert!(engine.config().servers[0].rcon_password.is_empty());
        }
        expect(fix(&both), "202 Accepted");
        assert!(!engine.config().servers[0].rcon_password.is_empty());
        for (field, base, value) in [("tool_access", json!(2), json!(1)), ("firewall_rule", json!(true), json!(false))] {
            let initial = expect(get(api, engine, "/profiles/alpha"), "200 OK");
            let edit = json!({"hostId": HOST_ID, "requestId": field, "revisions": {"identity_and_network": {
                "baseRevision": initial["profile"]["revisions"]["identity_and_network"],
                "fields": {field: {"base": base, "value": value}}
            }}});
            expect_error(
                send("/profiles/alpha/edit", edit.clone(), &both),
                "403 Forbidden",
                "permission_required",
            );
            expect(send("/profiles/alpha/edit", edit, &host), "202 Accepted");
        }
        assert_eq!(engine.config().servers[0].tool_access, 1);
        assert!(!engine.config().servers[0].firewall_rule);
    });
}

#[test]
fn checks_list_hides_a_hidden_server_from_a_legacy_login_only() {
    let root = own_dir("host-admin-checks");
    let mut hidden = installed(&root, "hidden", "Hidden");
    hidden.tool_access = 0;
    let shown = installed(&root, "shown", "Shown");
    with_api(vec![hidden, shown], |api, engine, _| {
        engine.set_check_issues_for_test(vec![
            checks::Issue {
                id: "restart:shown".into(),
                level: checks::Level::Advice,
                text: "Restart Shown".into(),
                fix: Some(checks::Fix::Restart("shown".into())),
                servers: vec![1],
                peers: Vec::new(),
            },
            checks::Issue {
                id: "peer:shown".into(),
                level: checks::Level::Problem,
                text: "Shown clashes with Hidden".into(),
                fix: None,
                servers: vec![1],
                peers: vec![0],
            },
            checks::Issue {
                id: "steamcmd".into(),
                level: checks::Level::Problem,
                text: "SteamCMD is missing".into(),
                fix: Some(checks::Fix::SetupSteamCmd),
                servers: Vec::new(),
                peers: Vec::new(),
            },
        ]);
        let all = expect(get(api, engine, "/profiles/shown/checks"), "200 OK");
        let ids: Vec<&str> = all["checks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["restart:shown", "peer:shown", "steamcmd"]);
        assert_eq!(all["checks"][0]["fix"]["kind"], "restart");
        assert_eq!(all["checks"][0]["fix"]["permission"], "operate");
        assert_eq!(all["checks"][1]["fix"], Value::Null);
        assert_eq!(all["checks"][2]["appWide"], true);
        assert_eq!(
            expect(get(api, engine, "/profiles/hidden/checks"), "200 OK")["checks"][0]["id"],
            "steamcmd"
        );

        let legacy = |path: &str| {
            api.dispatch_authenticated(
                engine,
                "GET",
                &format!("{BASE}{path}"),
                "",
                super::super::Authentication::Legacy(AUTH),
                None,
            )
        };
        expect_error(legacy("/profiles/hidden/checks"), "404 Not Found", "server_not_found");
        let told = expect(legacy("/profiles/shown/checks"), "200 OK");
        let ids: Vec<&str> = told["checks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["restart:shown", "steamcmd"], "a check naming the hidden server is left out");
    });
}

#[test]
fn a_row_for_several_cut_short_restarts_reaches_a_tool_without_its_hidden_server() {
    let root = own_dir("host-admin-cut-short");
    let mut servers: Vec<Server> = ["a", "b", "c", "d"].iter().map(|id| installed(&root, id, id)).collect();
    servers[1].tool_access = 0;
    // Tools may only watch this one, so nothing is really started here.
    servers[2].tool_access = 1;
    with_api(servers, |api, engine, _| {
        for (id, at) in [("a", 1_000), ("b", 9_000), ("c", 3_000), ("d", 2_000)] {
            let mark = crate::config::DownMark {
                at,
                planned: true,
                ..Default::default()
            };
            engine.config().down_marks.insert(id.into(), mark);
        }
        engine.know_down_marks();
        let found = {
            let config = engine.config().clone();
            let facts: Vec<_> = engine
                .live()
                .iter()
                .map(|entry| checks::CheckLive::new(entry, std::time::Instant::now()))
                .collect();
            checks::issues_for_engine(engine, &config, &facts)
        };
        engine.set_check_issues_for_test(found);
        let row = |reply: Reply| {
            let checks = expect(reply, "200 OK")["checks"].as_array().unwrap().clone();
            checks
                .into_iter()
                .find(|check| check["id"].as_str().unwrap().starts_with("interrupted:"))
                .unwrap()
        };
        let window = row(get(api, engine, "/profiles/a/checks"));
        assert_eq!(window["id"], "interrupted:9000:a:b:c:d");
        let tool = |method: &str, path: &str, body: &str| {
            let login = super::super::Authentication::Legacy(AUTH);
            api.dispatch_authenticated(engine, method, &format!("{BASE}{path}"), body, login, None)
        };
        let told = row(tool("GET", "/profiles/a/checks", ""));
        assert_eq!(told["id"], "interrupted:3000:a:c:d", "nothing of the hidden one, not even its time");
        assert!(told["text"].as_str().unwrap().starts_with("3 servers are stopped."), "{told}");
        assert_eq!(told["fix"]["kind"], "start");
        let ask = |check: &str| {
            let body = json!({"hostId": HOST_ID, "requestId": format!("cut-{}", check.len())}).to_string();
            tool("POST", &format!("/profiles/a/checks/{check}/fix"), &body)
        };
        expect_error(ask("interrupted:9000:a:b:c:d"), "409 Conflict", "operation_refused");
        assert_eq!(ask("interrupted:3000:a:c:d").0, "403 Forbidden", "its own id is known");
    });
}

#[test]
fn a_check_for_several_servers_reaches_each_and_one_that_opens_a_page_is_left_to_the_window() {
    let root = own_dir("host-admin-check-kinds");
    let servers = vec![installed(&root, "one", "One"), installed(&root, "two", "Two")];
    with_api(servers, |api, engine, _| {
        let check = |id: &str, fix, servers| checks::Issue {
            id: id.into(),
            level: checks::Level::Problem,
            text: id.into(),
            fix: Some(fix),
            servers,
            peers: Vec::new(),
        };
        engine.set_check_issues_for_test(vec![
            check("crashed:1:one", checks::Fix::OpenLog("one".into(), None), vec![0]),
            check(
                "api-wait:one:two",
                checks::Fix::UpdateAnyway(vec!["one".into(), "two".into()]),
                vec![0, 1],
            ),
        ]);
        let two = expect(get(api, engine, "/profiles/two/checks"), "200 OK");
        assert_eq!(two["checks"].as_array().unwrap().len(), 1);
        assert_eq!(two["checks"][0]["fix"]["kind"], "update_anyway");
        assert_eq!(two["checks"][0]["later"], Value::Null);
        let one = expect(get(api, engine, "/profiles/one/checks"), "200 OK");
        assert_eq!(
            (&one["checks"][0]["fix"]["kind"], &one["checks"][0]["fix"]["permission"]),
            (&json!("open_log"), &Value::Null)
        );
        assert_eq!(one["checks"][0]["later"], "Dismiss");
        expect_error(
            post(
                api,
                engine,
                "/profiles/one/checks/crashed:1:one/fix",
                json!({"hostId": HOST_ID, "requestId": "open-log"}),
            ),
            "409 Conflict",
            "operation_refused",
        );
        let asked = expect(
            post(
                api,
                engine,
                "/profiles/two/checks/api-wait:one:two/fix",
                json!({"hostId": HOST_ID, "requestId": "update-anyway"}),
            ),
            "200 OK",
        );
        assert_eq!(asked["confirmationRequired"], "group");
        assert_eq!(
            (&asked["update"], &asked["warning"]),
            (&json!(true), &json!(checks::PLUGINS_MAY_NOT_LOAD))
        );
    });
}

#[test]
fn server_api_status_install_and_a_planned_remove() {
    let root = own_dir("host-admin-server-api");
    let server = installed(&root, "alpha", "Alpha");
    let loader = server.win64().join("AsaApiLoader.exe");
    with_api(vec![server], |api, engine, _| {
        let status = expect(get(api, engine, "/profiles/alpha/server-api"), "200 OK");
        assert_eq!(status["serverApi"]["installed"], false);
        // Nothing to remove yet.
        expect_error(
            post(api, engine, "/profiles/alpha/server-api/remove/preview", json!({"hostId": HOST_ID})),
            "409 Conflict",
            "operation_refused",
        );
        // A running server is refused before a job is made.
        engine.live()[0].state = State::Running;
        expect_error(
            post(
                api,
                engine,
                "/profiles/alpha/server-api/install",
                json!({"hostId": HOST_ID, "requestId": "api-1"}),
            ),
            "409 Conflict",
            "operation_refused",
        );
        engine.live()[0].state = State::Stopped;

        std::fs::write(&loader, b"").unwrap();
        assert_eq!(
            expect(get(api, engine, "/profiles/alpha/server-api"), "200 OK")["serverApi"]["installed"],
            true
        );
        let plan = expect(
            post(api, engine, "/profiles/alpha/server-api/remove/preview", json!({"hostId": HOST_ID})),
            "200 OK",
        )["plan"]
            .clone();
        assert_eq!(plan["targets"]["name"], "Alpha");
        let plan_id = plan["id"].as_str().unwrap().to_owned();
        // Another caller can't use this caller's plan.
        expect_error(
            post_as(
                api,
                engine,
                "/profiles/alpha/server-api/remove/execute",
                json!({"hostId": HOST_ID, "requestId": "rm-other", "planId": plan_id}),
                OTHER,
            ),
            "403 Forbidden",
            "plan_not_yours",
        );
        let removing = expect(
            post(
                api,
                engine,
                "/profiles/alpha/server-api/remove/execute",
                json!({"hostId": HOST_ID, "requestId": "rm-1", "planId": plan_id}),
            ),
            "202 Accepted",
        );
        assert_eq!(removing["result"], "removing");
        assert!(removing["jobId"].is_string());
        // A plan is used once.
        expect_error(
            post(
                api,
                engine,
                "/profiles/alpha/server-api/remove/execute",
                json!({"hostId": HOST_ID, "requestId": "rm-2", "planId": plan_id}),
            ),
            "409 Conflict",
            "plan_used",
        );
    });
}

#[test]
fn mod_check_capabilities_describe_the_host_without_sending_a_key() {
    with_api(Vec::new(), |api, engine, _| {
        for key in ["", "   ", "private-mod-fixture"] {
            engine.config().curseforge_key = key.into();
            let read = expect(get(api, engine, "/settings"), "200 OK");
            assert_eq!(read["modChecksAvailable"], crate::mods::has_connection(key));
            assert_eq!(read["builtInModConnection"], crate::mods::has_connection(""));
            assert!(!read.to_string().contains("private-mod-fixture"));
        }
    });
}

#[test]
fn app_settings_commit_three_way_and_keep_secrets_and_links_write_only() {
    with_api(Vec::new(), |api, engine, _| {
        {
            let mut config = engine.config();
            config.discord_token = "secret-token".into();
            config.hooks = vec![crate::config::NamedHook {
                name: "Ops".into(),
                url: "https://example.invalid/hook".into(),
                ..Default::default()
            }];
        }
        let read = expect(get(api, engine, "/settings"), "200 OK");
        assert!(!read.to_string().contains("secret-token"));
        assert!(!read.to_string().contains("example.invalid"));
        assert_eq!(read["settings"]["passwords"]["discord_token"], "set");
        let tag = read["settings"]["app"]["hooks"][0]["tag"].clone();
        assert!(tag.as_str().is_some_and(|t| t.len() == 16), "a set link carries a keyed tag");
        assert_eq!(
            read["settings"]["app"]["hooks"],
            json!([{"name": "Ops", "url": "set", "at": 0, "tag": tag}])
        );
        let base = read["revisions"]["app"].as_str().unwrap().to_owned();

        // Another field moved meanwhile: the edit still applies, as its own field is unchanged.
        engine.config().stop_minutes = 9;
        let edit = |id: &str, field: &str, base_value: Value, value: Value| json!({"hostId": HOST_ID, "requestId": id, "revisions": {"app": {"baseRevision": base, "fields": {field: {"base": base_value, "value": value}}}}});
        let saved = expect(
            post(
                api,
                engine,
                "/settings/edit",
                edit("app-1", "restart_countdown", json!(15), json!(20)),
            ),
            "202 Accepted",
        );
        assert_eq!(saved["changedFields"], json!(["restart_countdown"]));
        assert_eq!(engine.config().restart_countdown, 20);
        // Repeated, it answers the same without applying again.
        engine.config().restart_countdown = 21;
        let again = expect(
            post(
                api,
                engine,
                "/settings/edit",
                edit("app-1", "restart_countdown", json!(15), json!(20)),
            ),
            "202 Accepted",
        );
        assert_eq!(again["jobId"], saved["jobId"]);
        assert_eq!(engine.config().restart_countdown, 21);
        expect_error(
            post(
                api,
                engine,
                "/settings/edit",
                edit("app-1", "restart_countdown", json!(15), json!(30)),
            ),
            "409 Conflict",
            "request_id_reused",
        );
        // Changed on the host since editing began: 409 with the host's value, nothing applied.
        let conflict = expect_error(
            post(
                api,
                engine,
                "/settings/edit",
                edit("app-2", "restart_countdown", json!(15), json!(30)),
            ),
            "409 Conflict",
            "revision_conflict",
        );
        assert_eq!(conflict["groups"][0]["fields"][0]["field"], "restart_countdown");
        assert_eq!(conflict["groups"][0]["fields"][0]["current"], 21);
        assert_eq!(engine.config().restart_countdown, 21);
        expect_error(
            post(
                api,
                engine,
                "/settings/edit",
                edit("app-3", "window_size", Value::Null, json!([1, 2])),
            ),
            "400 Bad Request",
            "unknown_field",
        );

        // A kept link stays, renamed, and a new one is added; the secret is replaced write-only.
        let current = expect(get(api, engine, "/settings"), "200 OK");
        let body = json!({"hostId": HOST_ID, "requestId": "app-4", "revisions": {
            "app": {"baseRevision": current["revisions"]["app"], "fields": {"hooks": {
                "base": current["settings"]["app"]["hooks"],
                "value": [{"name": "Ops renamed", "url": "set", "at": 0}, {"name": "New", "url": "https://example.invalid/new"}],
            }}},
            "passwords": {"baseRevision": current["revisions"]["passwords"], "fields": {"discord_token": {"value": "next-token"}}},
        }});
        expect(post(api, engine, "/settings/edit", body), "202 Accepted");
        {
            let config = engine.config();
            assert_eq!(config.hooks.len(), 2);
            assert_eq!(config.hooks[0].name, "Ops renamed");
            assert_eq!(config.hooks[0].url, "https://example.invalid/hook");
            assert_eq!(config.hooks[1].url, "https://example.invalid/new");
            assert_eq!(config.discord_token, "next-token");
        }
        // An old secrets revision is a conflict that never shows the value.
        let stale = expect_error(
            post(
                api,
                engine,
                "/settings/edit",
                json!({"hostId": HOST_ID, "requestId": "app-5", "revisions": {"passwords": {"baseRevision": current["revisions"]["passwords"], "fields": {"discord_token": {"value": "x"}}}}}),
            ),
            "409 Conflict",
            "revision_conflict",
        );
        assert!(!stale.to_string().contains("next-token"));
    });
}

#[cfg(target_os = "linux")]
#[test]
fn app_settings_and_host_paths_follow_permission_sets_and_socket_administrators() {
    use super::super::{
        operators::{self, Set},
        Authentication,
    };
    let root = own_dir("host-admin-permissions");
    with_api(vec![installed(&root, "alpha", "Alpha")], |api, engine, dir| {
        let now = chrono::Utc::now();
        let key = |id: &str, sets: Vec<Set>| {
            let (_, token) = operators::mint(dir, id.into(), sets, 7, id.into(), now).unwrap();
            operators::authenticate(dir, Some(&format!("Bearer {token}")), now).unwrap()
        };
        let read = key("read", vec![Set::Read]);
        let configure = key("configure", vec![Set::Read, Set::Configure]);
        let host = key("host", vec![Set::Read, Set::Configure, Set::Host]);
        let send = |method: &str, path: &str, body: &str, auth: Authentication<'_>| {
            api.dispatch_authenticated(engine, method, &format!("{BASE}{path}"), body, auth, None)
        };
        engine.config().hooks = vec![
            crate::config::NamedHook {
                name: "Ops".into(),
                url: "https://example.invalid/private".into(),
                ..Default::default()
            },
            crate::config::NamedHook {
                name: "Old".into(),
                kept: "unreadable".into(),
                ..Default::default()
            },
        ];
        let settings = expect(send("GET", "/settings", "", Authentication::Operator(&read)), "200 OK");
        let base = settings["revisions"]["app"].as_str().unwrap().to_owned();
        let edit = |id: &str, field: &str, from: Value, to: Value| {
            json!({"hostId": HOST_ID, "requestId": id, "revisions": {"app": {"baseRevision": base, "fields": {field: {"base": from, "value": to}}}}})
                .to_string()
        };
        let hooks = &settings["settings"]["app"]["hooks"];
        for (id, replacement) in [
            ("omit-all", json!([])),
            ("omit-locked", json!([hooks[0]])),
            ("unset-url", json!([{"name":"Ops", "url":"unset"}, hooks[1]])),
        ] {
            expect_error(
                send(
                    "POST",
                    "/settings/edit",
                    &edit(id, "hooks", hooks.clone(), replacement),
                    Authentication::Operator(&configure),
                ),
                "403 Forbidden",
                "permission_required",
            );
        }
        assert_eq!(engine.config().hooks[0].url, "https://example.invalid/private");
        assert_eq!(engine.config().hooks[1].kept, "unreadable");
        // A legacy login reads neither the settings nor any host path.
        expect_error(
            send("GET", "/settings", "", Authentication::Legacy(AUTH)),
            "403 Forbidden",
            "permission_required",
        );
        expect_error(
            send("GET", "/folders", "", Authentication::Legacy(AUTH)),
            "403 Forbidden",
            "permission_required",
        );
        // Read can't edit; configure edits policies but not paths; host edits paths.
        expect_error(
            send(
                "POST",
                "/settings/edit",
                &edit("p1", "stop_minutes", json!(15), json!(5)),
                Authentication::Operator(&read),
            ),
            "403 Forbidden",
            "permission_required",
        );
        expect(
            send(
                "POST",
                "/settings/edit",
                &edit("p2", "stop_minutes", json!(15), json!(5)),
                Authentication::Operator(&configure),
            ),
            "202 Accepted",
        );
        expect_error(
            send(
                "POST",
                "/settings/edit",
                &edit("p3", "servers_folder", json!(""), json!("/srv/ark")),
                Authentication::Operator(&configure),
            ),
            "403 Forbidden",
            "permission_required",
        );
        expect(
            send(
                "POST",
                "/settings/edit",
                &edit("p4", "servers_folder", json!(""), json!("/srv/ark")),
                Authentication::Operator(&host),
            ),
            "202 Accepted",
        );
        // A secret needs the credentials set.
        let secret = json!({"hostId": HOST_ID, "requestId": "p5", "revisions": {"passwords": {"baseRevision": settings["revisions"]["passwords"], "fields": {"web_password": {"value": "pw"}}}}}).to_string();
        expect_error(
            send("POST", "/settings/edit", &secret, Authentication::Operator(&host)),
            "403 Forbidden",
            "permission_required",
        );
        // Folders: host set only; a socket administrator browses, anyone else on the socket is refused at the door.
        expect_error(
            send("GET", "/folders", "", Authentication::Operator(&configure)),
            "403 Forbidden",
            "permission_required",
        );
        expect(send("GET", "/folders", "", Authentication::Operator(&host)), "200 OK");
        expect(send("GET", "/folders", "", Authentication::Socket(1000)), "200 OK");
        let (status, body) = super::super::serve_socket(engine, "GET", "/api/host/1/folders", "", 1000, false);
        assert_eq!(status, "403 Forbidden");
        assert_eq!(body["error"], "socket_administrator_required");
        // Countdown cancel is operate; ServerAPI install is host.
        let cancel = json!({"hostId": HOST_ID, "requestId": "p6"}).to_string();
        expect_error(
            send("POST", "/profiles/alpha/countdown/cancel", &cancel, Authentication::Operator(&read)),
            "403 Forbidden",
            "permission_required",
        );
        expect(
            send("POST", "/profiles/alpha/countdown/cancel", &cancel, Authentication::Legacy(AUTH)),
            "200 OK",
        );
        expect_error(
            send(
                "POST",
                "/profiles/alpha/server-api/install",
                &cancel,
                Authentication::Operator(&configure),
            ),
            "403 Forbidden",
            "permission_required",
        );
        // Import files needs the files set beside host.
        let files = json!({"hostId": HOST_ID, "folder": "/srv/source"}).to_string();
        expect_error(
            send(
                "POST",
                "/profiles/alpha/import-files/preview",
                &files,
                Authentication::Operator(&host),
            ),
            "403 Forbidden",
            "permission_required",
        );
    });
}

#[test]
fn an_import_plan_binds_mod_and_secret_changes_without_disclosing_them() {
    let root = own_dir("import-inputs");
    let found = installed(&root, "incoming", "Incoming");
    let dir = Path::new(&found.folder).join("Profile");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(found.ini_dir()).unwrap();
    let mods = dir.join("modInfos.json");
    let user = found.ini_dir().join("GameUserSettings.ini");
    std::fs::write(&mods, r#"[{"ProjectId":1234,"IsSelected":true}]"#).unwrap();
    std::fs::write(&user, "[ServerSettings]\nServerPassword=test-only-password\n").unwrap();
    with_api(vec![], |api, engine, _| {
        for i in 0..2 {
            let ask = json!({"hostId":HOST_ID,"kind":"install","folder":found.folder,"name":"Delta"});
            let plan = expect(post(api, engine, "/profiles/import/preview", ask), "200 OK")["plan"].clone();
            assert!(!plan.to_string().contains("test-only-password"));
            if i == 0 {
                std::fs::write(&mods, r#"[{"ProjectId":9876,"IsSelected":true}]"#).unwrap();
            } else {
                std::fs::write(&user, "[ServerSettings]\nServerPassword=changed\n").unwrap();
            }
            expect_error(
                post(
                    api,
                    engine,
                    "/profiles/import/execute",
                    json!({"hostId":HOST_ID,"requestId":format!("changed-{i}"),"planId":plan["id"]}),
                ),
                "409 Conflict",
                "plan_stale",
            );
            assert!(engine.config().servers.is_empty());
        }
    });
}

#[test]
fn profile_import_previews_what_it_adds_and_executes_once_with_the_plan() {
    let root = own_dir("host-admin-import");
    let existing = installed(&root, "alpha", "Alpha");
    // An install no server here uses yet.
    let found = installed(&root, "found", "Found");
    with_api(vec![existing], |api, engine, dir| {
        engine.use_test_settings_target(&dir.join("config.json"));
        engine.config().no_save = false;
        let ask = json!({"hostId": HOST_ID, "kind": "install", "folder": found.folder, "name": "Found one"});
        let plan = expect(post(api, engine, "/profiles/import/preview", ask), "200 OK")["plan"].clone();
        assert_eq!(plan["targets"]["profiles"][0]["name"], "Found one", "{plan}");
        assert_eq!(plan["targets"]["profiles"][0]["folder"], found.folder);
        assert!(plan["targets"]["profiles"][0]["port"].is_u64());
        // A name in use or the folder another server uses is refused at preview.
        expect_error(
            post(
                api,
                engine,
                "/profiles/import/preview",
                json!({"hostId": HOST_ID, "kind": "install", "folder": found.folder, "name": "alpha"}),
            ),
            "400 Bad Request",
            "invalid_request",
        );
        expect_error(
            post(
                api,
                engine,
                "/profiles/import/preview",
                json!({"hostId": HOST_ID, "kind": "install", "folder": format!("{}/../x", root.to_string_lossy())}),
            ),
            "400 Bad Request",
            "invalid_request",
        );
        expect_error(
            post(
                api,
                engine,
                "/profiles/import/preview",
                json!({"hostId": HOST_ID, "kind": "other", "folder": found.folder}),
            ),
            "400 Bad Request",
            "invalid_request",
        );
        let plan_id = plan["id"].as_str().unwrap();
        let started = expect(
            post(
                api,
                engine,
                "/profiles/import/execute",
                json!({"hostId": HOST_ID, "requestId": "imp-1", "planId": plan_id}),
            ),
            "202 Accepted",
        );
        assert_eq!(started["result"], "importing");
        wait_until(|| engine.config().servers.iter().any(|s| s.name == "Found one"));
        let replay = expect(
            post(
                api,
                engine,
                "/profiles/import/execute",
                json!({"hostId": HOST_ID, "requestId": "imp-1", "planId": plan_id}),
            ),
            "202 Accepted",
        );
        assert_eq!(replay["jobId"], started["jobId"]);
        assert_eq!(engine.config().servers.iter().filter(|s| s.name == "Found one").count(), 1);
    });
}

#[test]
fn an_install_preview_says_what_was_found_and_takes_the_map_it_is_sent() {
    let root = own_dir("import-found");
    let found = installed(&root, "found", "Found");
    std::fs::create_dir_all(found.ini_dir()).unwrap();
    let ini =
        "[SessionSettings]\nSessionName=Dino Bay\n[ServerSettings]\nServerPassword=test-only-join\nServerAdminPassword=test-only-admin\n";
    std::fs::write(found.ini_dir().join("GameUserSettings.ini"), ini).unwrap();
    let world = |map: &str, bytes: &str| {
        let dir = Path::new(&found.folder)
            .join("ShooterGame")
            .join("Saved")
            .join("SavedArks")
            .join(map);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{map}.ark")), bytes).unwrap();
    };
    world("TheIsland_WP", "world");
    world("Ragnarok_WP", "world");
    with_api(vec![], |api, engine, dir| {
        engine.use_test_settings_target(&dir.join("config.json"));
        engine.config().no_save = false;
        let ask = |extra: Value| {
            let mut body = json!({"hostId": HOST_ID, "kind": "install", "folder": found.folder});
            body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            post(api, engine, "/profiles/import/preview", body)
        };
        let plan = expect(ask(json!({})), "200 OK")["plan"].clone();
        let facts = &plan["targets"]["found"]["facts"];
        assert!(facts["map"].is_null(), "two worlds leave it to be asked: {plan}");
        assert_eq!(facts["worlds"].as_array().unwrap().len(), 2);
        assert_eq!((&facts["joinPassword"], &facts["adminPassword"]), (&json!(true), &json!(true)));
        assert_eq!(plan["targets"]["profiles"][0]["name"], "Dino Bay");
        assert!(!plan.to_string().contains("test-only-"), "{plan}");
        for bad in ["", "Two words", "A?listen", "../up"] {
            expect_error(ask(json!({"map": bad})), "400 Bad Request", "invalid_request");
        }
        let plan = expect(ask(json!({"map": "Ragnarok_WP", "name": "Bay"})), "200 OK")["plan"].clone();
        assert_eq!(plan["targets"]["profiles"][0]["map"], "Ragnarok_WP");
        // A server that runs saves its world again. That is no reason to look everything over again.
        world("Ragnarok_WP", "a world that has grown");
        expect(
            post(
                api,
                engine,
                "/profiles/import/execute",
                json!({"hostId": HOST_ID, "requestId": "found-1", "planId": plan["id"]}),
            ),
            "202 Accepted",
        );
        wait_until(|| engine.config().servers.iter().any(|s| s.name == "Bay" && s.map == "Ragnarok_WP"));
        // It has a server now, and the refusal names it once the import has ended.
        wait_until(|| {
            let refused = expect_error(ask(json!({})), "409 Conflict", "operation_refused");
            refused["message"] == "Bay already uses that folder."
        });
    });
}

#[test]
fn an_install_takes_its_world_from_the_save_folder_it_is_sent() {
    let root = own_dir("import-saves");
    let found = installed(&root, "found", "Found");
    let world = |folder: &str| {
        let dir = Path::new(&found.folder)
            .join("ShooterGame")
            .join("Saved")
            .join(folder)
            .join("Ragnarok_WP");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Ragnarok_WP.ark"), "world").unwrap();
    };
    world("MyWorld");
    world("My World");
    with_api(vec![], |api, engine, dir| {
        engine.use_test_settings_target(&dir.join("config.json"));
        engine.config().no_save = false;
        let ask = |extra: Value| {
            let mut body = json!({"hostId": HOST_ID, "kind": "install", "folder": found.folder});
            body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            post(api, engine, "/profiles/import/preview", body)
        };
        // One that can't choose is told that its plan starts a new world.
        let plan = expect(ask(json!({})), "200 OK")["plan"].clone();
        let warnings = plan["warnings"].to_string();
        assert!(
            warnings.contains("would start a new one") && warnings.contains("Ragnarok_WP in the save folder MyWorld"),
            "{warnings}"
        );
        for bad in [
            json!({"saveFolder": "MyWorld"}),
            json!({"map": "Ragnarok_WP", "saveFolder": "Elsewhere"}),
            json!({"map": "TheIsland_WP", "saveFolder": "MyWorld"}),
            json!({"map": "Ragnarok_WP", "saveFolder": "My World"}),
            json!({"map": "Ragnarok_WP", "saveFolder": "../MyWorld"}),
        ] {
            expect_error(ask(bad), "400 Bad Request", "invalid_request");
        }
        let plan = expect(ask(json!({"map": "Ragnarok_WP", "saveFolder": "MyWorld"})), "200 OK")["plan"].clone();
        assert!(!plan["warnings"].to_string().contains("would start a new one"));
        expect(
            post(
                api,
                engine,
                "/profiles/import/execute",
                json!({"hostId": HOST_ID, "requestId": "saves-1", "planId": plan["id"]}),
            ),
            "202 Accepted",
        );
        wait_until(|| {
            let config = engine.config();
            config.servers.iter().any(|s| s.saves_dir().join("Ragnarok_WP.ark").is_file())
        });
    });
}

#[test]
fn an_install_plan_never_starts_a_new_world_unsaid() {
    let root = own_dir("import-unsaid");
    let world = |name: &str, folders: &[&str]| {
        let found = installed(&root, name, name);
        for folder in folders {
            let dir = Path::new(&found.folder).join("ShooterGame").join("Saved").join(folder);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("TheIsland_WP.ark"), "world").unwrap();
        }
        found.folder
    };
    let none = world("none", &[]);
    let stray = world("stray", &["SavedArks/Old"]);
    let twice = world("twice", &["SavedArks/TheIsland_WP", "MyWorld/TheIsland_WP"]);
    let usual = world("usual", &["SavedArks/TheIsland_WP"]);
    with_api(vec![], |api, engine, _| {
        let warnings = |folder: &str, map: Option<&str>| {
            let mut body = json!({"hostId": HOST_ID, "kind": "install", "folder": folder});
            if let Some(map) = map {
                body["map"] = map.into();
            }
            expect(post(api, engine, "/profiles/import/preview", body), "200 OK")["plan"]["warnings"].to_string()
        };
        for map in [None, Some("TheIsland_WP")] {
            assert!(warnings(&none, map).contains("No world was found, so this server would start a new one."));
            let said = warnings(&stray, map);
            assert!(said.contains("is in the folder Old") && said.contains("start a new one"), "{said}");
            assert!(!warnings(&usual, map).contains("new one"));
        }
        // One that can't choose between two is told which it gets.
        assert!(warnings(&twice, None).contains("TheIsland_WP in the save folder MyWorld"));
        assert!(!warnings(&twice, Some("TheIsland_WP")).contains("MyWorld"));
    });
}

#[test]
fn a_folder_with_several_installs_lists_them_and_plans_the_first_free_one() {
    let root = own_dir("import-several");
    let used = installed(&root, "a", "Alpha");
    let free = installed(&root, "b", "Beta");
    with_api(vec![used], |api, engine, _| {
        let ask = json!({"hostId": HOST_ID, "kind": "install", "folder": root.to_string_lossy()});
        let plan = expect(post(api, engine, "/profiles/import/preview", ask), "200 OK")["plan"].clone();
        let installs = plan["targets"]["found"]["installs"].as_array().unwrap();
        let taken: Vec<_> = installs
            .iter()
            .map(|one| (one["name"].as_str().unwrap(), one["taken"] == true))
            .collect();
        assert_eq!(taken, [("a", true), ("b", false)], "{plan}");
        assert_eq!(plan["targets"]["profiles"][0]["folder"], free.folder);
    });
}

#[test]
fn import_files_needs_a_stopped_server_and_a_fresh_plan() {
    let root = own_dir("host-admin-import-files");
    let target = installed(&root, "alpha", "Alpha");
    let source = installed(&root, "source", "Source");
    with_api(vec![target], |api, engine, _| {
        let ask = json!({"hostId": HOST_ID, "folder": source.folder, "withoutSaves": true});
        engine.live()[0].state = State::Running;
        expect_error(
            post(api, engine, "/profiles/alpha/import-files/preview", ask.clone()),
            "409 Conflict",
            "operation_refused",
        );
        engine.live()[0].state = State::Stopped;
        let plan = expect(post(api, engine, "/profiles/alpha/import-files/preview", ask), "200 OK")["plan"].clone();
        assert_eq!(plan["targets"]["name"], "Alpha");
        assert_eq!(plan["targets"]["withoutSaves"], true);
        assert!(plan["targets"]["source"].as_str().unwrap().ends_with("source"));
        // The server started since: the plan is stale and nothing is copied.
        engine.live()[0].state = State::Running;
        expect_error(
            post(
                api,
                engine,
                "/profiles/alpha/import-files/execute",
                json!({"hostId": HOST_ID, "requestId": "files-1", "planId": plan["id"]}),
            ),
            "409 Conflict",
            "plan_stale",
        );
    });
}

#[cfg(not(target_os = "linux"))]
#[test]
fn a_windows_web_password_keeps_its_routes_but_never_reaches_host_wide_settings() {
    use super::super::Authentication;
    let root = own_dir("host-admin-windows-legacy");
    with_api(vec![installed(&root, "alpha", "Alpha")], |api, engine, _| {
        let send = |method: &str, path: &str, body: &str| {
            api.dispatch_authenticated(engine, method, &format!("{BASE}{path}"), body, Authentication::Legacy(AUTH), None)
        };
        expect(send("GET", "/profiles", ""), "200 OK");
        for (method, path) in [
            ("GET", "/settings"),
            ("POST", "/settings/edit"),
            ("GET", "/folders"),
            ("POST", "/profiles/create"),
            ("POST", "/steamcmd/setup"),
        ] {
            let body = json!({"hostId": HOST_ID, "requestId": "w1"}).to_string();
            let told = expect_error(send(method, path, &body), "403 Forbidden", "permission_required");
            assert_eq!(told["message"], "This host's web password can't change host-wide settings");
        }
        // Signed in with a key, it hears of the key.
        let key = crate::config::new_api_key("Phone").unwrap();
        let header = format!("Bearer {}", key.key);
        engine.config().api_keys.push(key);
        let path = format!("{BASE}/settings");
        let reply = api.dispatch_authenticated(engine, "GET", &path, "", Authentication::Legacy(&header), None);
        let told = expect_error(reply, "403 Forbidden", "permission_required");
        assert_eq!(told["message"], "This access key can't change host-wide settings");
    });
}

#[cfg(unix)]
#[test]
fn a_server_api_removal_preview_names_a_profile_reaching_the_install_through_a_link() {
    let root = own_dir("host-admin-server-api-link");
    let alpha = installed(&root, "alpha", "Alpha");
    std::fs::write(alpha.win64().join("AsaApiLoader.exe"), b"").unwrap();
    std::os::unix::fs::symlink(root.join("alpha"), root.join("beta")).unwrap();
    let beta = Server {
        name: "Beta".into(),
        endpoint: "beta".into(),
        folder: root.join("beta").to_string_lossy().into_owned(),
        tool_access: 2,
        ..Server::default()
    };
    with_api(vec![alpha, beta], |api, engine, _| {
        let plan = expect(
            post(api, engine, "/profiles/alpha/server-api/remove/preview", json!({"hostId": HOST_ID})),
            "200 OK",
        )["plan"]
            .clone();
        assert_eq!(plan["targets"]["sharedWith"], json!(["Beta"]), "{plan}");
    });
}

#[test]
fn an_app_settings_edit_refused_part_way_changes_nothing() {
    with_api(Vec::new(), |api, engine, _| {
        let read = expect(get(api, engine, "/settings"), "200 OK");
        let validate = engine.config().always_validate;
        let body = json!({"hostId": HOST_ID, "requestId": "half", "revisions": {"app": {
            "baseRevision": read["revisions"]["app"],
            "fields": {
                "always_validate": {"base": validate, "value": !validate},
                "hooks": {"base": read["settings"]["app"]["hooks"], "value": [{"name": "Gone", "url": "set", "at": 5}]},
            },
        }}});
        expect_error(post(api, engine, "/settings/edit", body), "400 Bad Request", "invalid_request");
        assert_eq!(
            engine.config().always_validate,
            validate,
            "the field before the refused one is put back"
        );
    });
}

#[test]
fn replacing_an_alert_link_someone_replaced_meanwhile_is_a_conflict() {
    with_api(Vec::new(), |api, engine, _| {
        engine.config().hooks = vec![crate::config::NamedHook {
            name: "Ops".into(),
            url: "https://example.invalid/first".into(),
            ..Default::default()
        }];
        let read = expect(get(api, engine, "/settings"), "200 OK");
        let replace = |id: &str, url: &str| {
            json!({"hostId": HOST_ID, "requestId": id, "revisions": {"app": {"baseRevision": read["revisions"]["app"], "fields": {"hooks": {
                "base": read["settings"]["app"]["hooks"],
                "value": [{"name": "Ops", "url": url}],
            }}}}})
        };
        expect(
            post(api, engine, "/settings/edit", replace("link-a", "https://example.invalid/second")),
            "202 Accepted",
        );
        let conflict = expect_error(
            post(api, engine, "/settings/edit", replace("link-b", "https://example.invalid/third")),
            "409 Conflict",
            "revision_conflict",
        );
        assert_eq!(conflict["groups"][0]["fields"][0]["field"], "hooks", "{conflict}");
        assert!(
            conflict["groups"][0]["fields"][0]["lastChange"].is_object(),
            "hooks conflict should preserve lastChange attribution: {conflict}"
        );
        assert!(!conflict.to_string().contains("example.invalid"), "the link itself is never served");
        assert_eq!(engine.config().hooks[0].url, "https://example.invalid/second");
        // Verify Revisions memory never retains the plaintext webhook URL.
        let revisions = crate::engine::lock(&api.revisions);
        let stored = revisions
            .values(&crate::host::revisions::SettingsGroup::App)
            .and_then(|m| m.get("hooks"))
            .unwrap();
        assert!(
            !stored.to_string().contains("example.invalid"),
            "plaintext URL retained in Revisions: {stored}"
        );
    });
}

#[test]
fn app_secret_conflict_preserves_last_change_even_after_plain_app_sync() {
    with_api(Vec::new(), |api, engine, _| {
        let initial = expect(get(api, engine, "/settings"), "200 OK");
        let stale_pw_rev = initial["revisions"]["passwords"].clone();
        expect(
            post(
                api,
                engine,
                "/settings/edit",
                json!({
                    "hostId": HOST_ID,
                    "requestId": "pw-1",
                    "revisions": {
                        "passwords": {
                            "baseRevision": stale_pw_rev,
                            "fields": {"web_password": {"value": "first-secret"}}
                        }
                    }
                }),
            ),
            "202 Accepted",
        );
        // A plain app setting edit triggers sync_group(SettingsGroup::App, ...) and must not wipe secret attribution.
        expect(
            post(
                api,
                engine,
                "/settings/edit",
                json!({
                    "hostId": HOST_ID,
                    "requestId": "plain-1",
                    "revisions": {
                        "app": {
                            "baseRevision": initial["revisions"]["app"],
                            "fields": {"always_validate": {"base": false, "value": true}}
                        }
                    }
                }),
            ),
            "202 Accepted",
        );
        let conflict = expect_error(
            post(
                api,
                engine,
                "/settings/edit",
                json!({
                    "hostId": HOST_ID,
                    "requestId": "pw-2",
                    "revisions": {
                        "passwords": {
                            "baseRevision": stale_pw_rev,
                            "fields": {"web_password": {"value": "second-secret"}}
                        }
                    }
                }),
            ),
            "409 Conflict",
            "revision_conflict",
        );
        assert_eq!(conflict["groups"][0]["group"], "secrets", "{conflict}");
        assert_eq!(conflict["groups"][0]["fields"][0]["field"], "web_password", "{conflict}");
        assert!(
            conflict["groups"][0]["fields"][0]["lastChange"].is_object(),
            "app password conflict should include lastChange: {conflict}"
        );
        assert!(!conflict.to_string().contains("first-secret"));

        // Simultaneous conflict on both `app` and `passwords` reports distinct groups ("app" and "secrets").
        let both = expect_error(
            post(
                api,
                engine,
                "/settings/edit",
                json!({
                    "hostId": HOST_ID,
                    "requestId": "both-conflict",
                    "revisions": {
                        "app": {
                            "baseRevision": initial["revisions"]["app"],
                            "fields": {"always_validate": {"base": false, "value": false}}
                        },
                        "passwords": {
                            "baseRevision": stale_pw_rev,
                            "fields": {"web_password": {"value": "third-secret"}}
                        }
                    }
                }),
            ),
            "409 Conflict",
            "revision_conflict",
        );
        let groups: Vec<&str> = both["groups"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|g| g["group"].as_str())
            .collect();
        assert_eq!(groups, vec!["app", "secrets"], "{both}");
    });
}
