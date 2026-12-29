use super::*;
use crate::{
    config::{Config, Server},
    engine::State,
    host::{TestClock, TestRandom},
    paths::own_dir,
};
use serde_json::json;

const AUTH: &str = "Bearer synthetic-test-one";
const OTHER: &str = "Bearer synthetic-test-two";
const HOST_ID: &str = "fixture-host";
const BASE: &str = "/api/host/1";

#[test]
fn remote_mod_review_keeps_unknown_baselines_and_files_explicit() {
    fixture(|api, engine, _| {
        engine.config().servers[0].tool_access = crate::config::WATCH_ONLY;
        let path = "/api/host/1/profiles/test-id/stats/mod-review";
        let (_, body) = api.dispatch_authenticated(engine, "GET", path, "", Authentication::Legacy("test"), None);
        assert_eq!(body["profileId"], "test-id");
        assert_eq!(body["holdEmptyMods"], false);
        assert_eq!(body["emptyModRisk"], false);
        assert!(body["readyMods"].is_null());
        assert!(body["installedFiles"].is_null());
        assert!(body["notes"][0].as_str().unwrap().contains("No successful start"));
        assert_eq!(body["findings"][0]["code"], "noBaseline");
        assert_eq!(body["findings"][0]["severity"], "note");
        assert_eq!(body["findings"][0]["message"], body["notes"][0]);
    });
}

#[test]
fn legacy_history_and_statistics_obey_per_server_visibility() {
    fixture(|api, engine, _| {
        for route in [
            "stats/startup",
            "stats/mod-review",
            "stats/mod-requirements",
            "stats/live",
            "stats/1h",
            "players",
            "players/history",
        ] {
            let path = format!("{BASE}/profiles/test-id/{route}");
            engine.config().servers[0].tool_access = 0;
            let get = || api.dispatch_authenticated(engine, "GET", &path, "", Authentication::Legacy("test"), None);
            assert_eq!(get().0, "404 Not Found", "{route}");
            engine.config().servers[0].tool_access = crate::config::WATCH_ONLY;
            assert_eq!(get().0, "200 OK", "{route}");
        }
    });
}

/// What a web password or access key needs on a server, by route. A change here is a change in who may do what.
#[test]
fn every_route_declares_what_a_dashboard_login_needs() {
    use Access::{Control, Risky, Visible};
    let gated = [
        ("GET", "checks", Visible),
        ("POST", "checks/c/fix", Visible),
        ("POST", "mods/copy", Visible),
        ("GET", "backups", Visible),
        ("POST", "backups/player-search", Visible),
        ("GET", "players", Visible),
        ("GET", "players/history", Visible),
        ("GET", "stats/live", Visible),
        ("GET", "standard", Visible),
        ("POST", "standard", Visible),
        ("GET", "ini", Visible),
        ("POST", "ini", Control),
        ("POST", "backups/create", Control),
        ("POST", "backups/test", Control),
        ("POST", "backups/restore/preview", Control),
        ("POST", "backups/restore/execute", Risky),
        ("POST", "backups/undo-restore/preview", Control),
        ("POST", "backups/undo-restore/execute", Risky),
        ("POST", "wipe/preview", Control),
        ("POST", "wipe/execute", Risky),
        ("POST", "backups/prune/preview", Control),
        ("POST", "backups/prune/execute", Control),
    ];
    for (method, route, need) in gated {
        let path = format!("{BASE}/profiles/test-id/{route}");
        let found = Route::parse(method, &path).unwrap().tool_access();
        assert_eq!(found, Some(("test-id", need)), "{method} {route}");
    }
    // Everything an owner does day to day, which must go on working on a server left Hidden, as new ones are.
    let open = [
        ("GET", "profiles"),
        ("GET", "profiles/test-id"),
        ("POST", "profiles/test-id/edit"),
        ("POST", "profiles/test-id/rename"),
        ("POST", "profiles/test-id/start"),
        ("POST", "profiles/test-id/stop"),
        ("POST", "profiles/test-id/restart"),
        ("POST", "profiles/test-id/update"),
        ("POST", "profiles/test-id/kill/execute"),
        ("POST", "profiles/test-id/countdown/cancel"),
        ("POST", "profiles/test-id/rcon"),
        ("POST", "profiles/test-id/players/kick"),
        ("POST", "profiles/test-id/mods/add"),
        ("GET", "profiles/test-id/logs"),
        ("GET", "profiles/test-id/backups/players"),
        ("POST", "profiles/test-id/remove/preview"),
        ("POST", "bulk/stop-all/execute"),
        ("POST", "bulk/kill-all/execute"),
        ("GET", "events"),
        ("GET", "jobs/x"),
        ("GET", "transfers"),
    ];
    for (method, route) in open {
        let path = format!("{BASE}/{route}");
        assert_eq!(Route::parse(method, &path).unwrap().tool_access(), None, "{method} {route}");
    }
}

#[test]
fn one_check_refuses_each_level_with_what_to_change() {
    fixture(|api, engine, _| {
        let post = |route: &str| {
            let path = format!("{BASE}/profiles/test-id/{route}");
            api.dispatch_authenticated(engine, "POST", &path, "{}", Authentication::Legacy("test"), None)
        };
        let access = |level: u8, risky: bool| {
            let mut config = engine.config();
            config.servers[0].tool_access = level;
            config.cli_allow_risky = risky;
        };
        // A Linux host refuses these callers any settings file edit before it looks at the server.
        let routes = if cfg!(target_os = "linux") {
            ["backups/test", "backups/create", "wipe/preview", "wipe/execute"]
        } else {
            ["ini", "backups/create", "wipe/preview", "wipe/execute"]
        };
        access(0, true);
        for route in routes {
            let (status, body) = post(route);
            assert_eq!((status, &body["error"]), ("404 Not Found", &json!("server_not_found")), "{route}");
            assert!(body["message"].as_str().unwrap().contains("hidden from tools"), "{body}");
        }
        // Signing in is still enough to run the server.
        let stop = json!({"hostId": HOST_ID, "requestId": "stop-hidden", "minutes": 0}).to_string();
        let path = format!("{BASE}/profiles/test-id/stop");
        let (_, body) = api.dispatch_authenticated(engine, "POST", &path, &stop, Authentication::Legacy("test"), None);
        assert!(!body.to_string().contains("hidden"), "{body}");
        access(crate::config::WATCH_ONLY, true);
        for route in routes {
            let (status, body) = post(route);
            assert_eq!(
                (status, &body["error"]),
                ("403 Forbidden", &json!("permission_required")),
                "{route}"
            );
            assert!(body["message"].as_str().unwrap().contains("needs Control"), "{body}");
        }
        access(crate::config::CONTROL, false);
        let (status, body) = post("wipe/execute");
        assert_eq!(status, "403 Forbidden");
        assert!(body["message"].as_str().unwrap().contains("Risky actions are turned off"), "{body}");
        // Operator keys and the host's own administrators have permission sets instead.
        access(0, false);
        let path = format!("{BASE}/profiles/test-id/wipe/execute");
        let (status, _) = api.dispatch(engine, "POST", &path, "{}", AUTH, None);
        assert_eq!(status, "400 Bad Request");
    });
}

#[test]
fn the_activity_record_names_changes_by_the_routes_own_words() {
    let named = |route: &str| change(&format!("{BASE}/{route}")).map(|(action, id)| (action, id.unwrap_or_default()));
    let expected = [
        ("profiles/my%2Did/start", "start", "my-id"),
        ("profiles/a/backups/restore/execute", "backups restore", "a"),
        ("profiles/a/checks/secret-looking/fix", "checks fix", "a"),
        ("profiles/a/players/kick", "players kick", "a"),
        ("profiles/create", "profiles create", ""),
        ("profiles/import/execute", "profiles import", ""),
        ("jobs/some-id/cancel", "jobs cancel", ""),
        ("transfers/some-id/finalize", "transfers finalize", ""),
        ("bulk/stop-all/execute", "bulk stop-all", ""),
        ("settings/links/test", "settings links test", ""),
    ];
    for (route, action, id) in expected {
        assert_eq!(named(route), Some((action.to_owned(), id.to_owned())), "{route}");
    }
    for route in [
        "profiles/a/wipe/preview",
        "profiles/a/backups/test",
        "profiles/a/backups/player-search",
        "profiles/a/live/refresh",
        "players/investigate",
        "transfers",
        "transfers/x/chunk",
        "no/such/route",
    ] {
        assert_eq!(named(route), None, "{route}");
    }
}

#[test]
fn calendar_metadata_respects_visibility_and_keeps_profile_shape() {
    fixture(|api, engine, _| {
        let legacy = || {
            api.dispatch_authenticated(engine, "GET", "/api/host/1/profiles", "", Authentication::Legacy("test"), None)
                .1
        };
        engine.config().servers[0].tool_access = 0;
        assert!(legacy()["schedules"].get("test-id").is_none());
        {
            let mut config = engine.config();
            let server = &mut config.servers[0];
            server.tool_access = crate::config::WATCH_ONLY;
            server.cluster_id = "cluster-one".into();
            server.restart_enabled = true;
            server.restart_days = crate::schedule::ALL_DAYS;
            server.next_wipe = Some("2027-01-01".into());
        }
        let list = legacy();
        assert_eq!(list["scheduleVersion"], 1);
        assert!(list["profiles"][0].get("schedule").is_none());
        assert_eq!(list["schedules"]["test-id"]["canEdit"], false);
        assert_eq!(list["schedules"]["test-id"]["clusterId"], "cluster-one");
        assert_eq!(list["schedules"]["test-id"]["nextWipe"], "2027-01-01");
        assert_eq!(list["schedules"]["test-id"]["deliveredRates"], json!({}));
        assert!(list["hostTimeUtc"].is_string() && list["utcOffsetSeconds"].is_i64());
    });
}

fn engine() -> Arc<Engine> {
    Engine::new(
        Config {
            servers: vec![Server {
                name: "Island".into(),
                endpoint: "test-id".into(),
                ..Server::default()
            }],
            no_save: true,
            ..Config::default()
        },
        false,
    )
}

pub(super) fn fixture(test: impl FnOnce(&HostApi<'_>, &Arc<Engine>, &TestClock)) {
    let dir = own_dir("host-api-contract");
    let clock = Arc::new(TestClock::new(1_000));
    let random = TestRandom::new(23);
    let api = HostApi::open_with_key(&dir, HOST_ID.to_string(), b"fixture", &clock, &random, 2).unwrap();
    test(&api, &engine(), &clock);
}

fn call(api: &HostApi<'_>, engine: &Arc<Engine>, path: &str, body: Value) -> Reply {
    request(api, engine, path, body, AUTH)
}

fn request(api: &HostApi<'_>, engine: &Arc<Engine>, path: &str, body: Value, auth: &str) -> Reply {
    if body.is_null() {
        api.dispatch(engine, "GET", &format!("{BASE}{path}"), "", auth, None)
    } else {
        api.dispatch(engine, "POST", &format!("{BASE}{path}"), &body.to_string(), auth, None)
    }
}

fn expect(reply: Reply, status: &str) -> Value {
    assert_eq!(reply.0, status, "{}", reply.1);
    reply.1
}

fn error(reply: Reply, status: &str, code: &str) -> Value {
    let body = expect(reply, status);
    assert_eq!(body["error"], code, "{body}");
    assert!(body["message"].is_string());
    assert!(body["fields"].is_array());
    body
}

#[cfg(target_os = "linux")]
#[test]
fn settings_history_restore_requires_host_configure_and_credentials_in_both_phases() {
    use operators::Set::{Configure, Credentials, Host};

    fixture(|api, engine, clock| {
        let dir = lock(&api.state).dir.clone();
        let now = chrono::Utc.timestamp_millis_opt(clock.now_ms()).unwrap();
        for (id, sets) in [
            ("no-host", vec![Configure, Credentials]),
            ("no-configure", vec![Host, Credentials]),
            ("no-credentials", vec![Host, Configure]),
            ("full", vec![Host, Configure, Credentials]),
        ] {
            let (_, token) = operators::mint(&dir, id.into(), sets, 1, id.into(), now).unwrap();
            let key = operators::authenticate(&dir, Some(&format!("Bearer {token}")), now).unwrap();
            for phase in ["preview", "execute"] {
                let path = format!("{BASE}/settings/history/restore/{phase}");
                // No real settings file is touched. Only authorized callers reach body validation.
                let send = |auth| api.dispatch_authenticated(engine, "POST", &path, "{}", auth, None);
                let reply = send(Authentication::Operator(&key));
                if id == "full" {
                    error(reply, "400 Bad Request", "invalid_request");
                    error(send(Authentication::Socket(1000)), "400 Bad Request", "invalid_request");
                } else {
                    error(reply, "403 Forbidden", "permission_required");
                }
            }
        }
    });
}

#[test]
fn startup_retries_state_on_the_next_request() {
    let dir = own_dir("host-startup-retry");
    let blocked = dir.join("host-state.automation-held");
    std::fs::create_dir(&blocked).unwrap();
    let clock = Arc::new(TestClock::new(1_000));
    let random = TestRandom::new(23);
    let cache = Mutex::new(None);
    let engine = engine();
    let probe = || dispatch_at(&cache, &dir, &clock, &random, &engine, ("GET", PROBE, "", AUTH, None));
    error(probe(), "503 Service Unavailable", "state_unavailable");
    std::fs::remove_dir(blocked).unwrap();
    assert!(expect(probe(), "200 OK")["hostId"].is_string());
}

#[test]
fn startup_state_failure_still_accepts_only_a_valid_graceful_stop() {
    let dir = own_dir("host-startup-stop");
    let blocked = dir.join("host-state.automation-held");
    std::fs::create_dir(&blocked).unwrap();
    let clock = Arc::new(TestClock::new(1_000));
    let random = TestRandom::new(23);
    let identity = identity::Identity::open(&dir, &random).unwrap();
    let cache = Mutex::new(None);
    let engine = engine();
    engine.live()[0].state = State::Starting;
    let post = |route, body: Value| {
        let path = format!("{BASE}/profiles/test-id/{route}");
        dispatch_at(
            &cache,
            &dir,
            &clock,
            &random,
            &engine,
            ("POST", &path, &body.to_string(), AUTH, None),
        )
    };
    let input = json!({"hostId": identity.id, "requestId": "stop", "minutes": 0});
    error(post("restart", input.clone()), "503 Service Unavailable", "state_unavailable");
    error(
        post("kill/preview", json!({"hostId": identity.id})),
        "503 Service Unavailable",
        "state_unavailable",
    );
    let accepted = expect(post("stop", input), "202 Accepted");
    assert_eq!(accepted["hostId"], identity.id);
    assert!(accepted["warning"].is_string());
    assert_eq!(accepted.get("jobId"), Some(&Value::Null));
    assert!(engine.live()[0].auto_start_paused_until.is_some());
    error(
        post("stop", json!({"hostId": "another-host", "requestId": "stop", "minutes": 0})),
        "409 Conflict",
        "host_mismatch",
    );
    let api = lock(&cache).clone().unwrap();
    let mut state = lock(&api.state);
    assert!(state.watching_stops);
    std::fs::remove_dir(blocked).unwrap();
    engine.live()[0].state = State::Stopped;
    state.refresh_stops(&engine, clock.as_ref()).unwrap();
    let log = std::fs::read_to_string(dir.join("host-audit.jsonl")).unwrap();
    assert_eq!(log.matches("\"outcome\":\"unrecorded\"").count(), 1, "{log}");
}

#[test]
fn idle_refresh_reopens_audit_and_replays_the_unrecorded_start() {
    let dir = own_dir("host-idle-audit");
    let audit = dir.join("host-audit.jsonl");
    std::fs::create_dir(&audit).unwrap();
    let clock = Arc::new(TestClock::new(1_000));
    let random = TestRandom::new(23);
    let engine = engine();
    engine.live()[0].state = State::Starting;
    let api = HostApi::open_with_key(&dir, HOST_ID.into(), b"fixture", &clock, &random, 2).unwrap();
    let plan = preview(&api, &engine);
    let body = expect(
        call(&api, &engine, "/profiles/test-id/kill/execute", execute(&plan, "kill")),
        "202 Accepted",
    );
    assert!(body["warning"].is_string());
    let mut state = lock(&api.state);
    assert!(state.watching_stops);
    std::fs::remove_dir(&audit).unwrap();
    state.refresh_stops(&engine, clock.as_ref()).unwrap();
    let log = std::fs::read_to_string(audit).expect("idle refresh did not reopen the audit log");
    assert_eq!(log.matches("\"outcome\":\"unrecorded\"").count(), 1, "{log}");
}

#[test]
fn capability_probe_and_unknown_paths() {
    let dir = own_dir("host-identity-contract");
    let random = TestRandom::new(14);
    let first = identity::Identity::load(&dir, "test-machine-a", &random).unwrap();
    let same = identity::Identity::load(&dir, "test-machine-a", &random).unwrap();
    assert_eq!(first.id.len(), 32);
    assert_eq!(first.id, same.id);
    let key = first.revision_key(&dir, &random).unwrap();
    assert_eq!(key.as_ref(), same.revision_key(&dir, &random).unwrap().as_ref());
    let moved = identity::Identity::load(&dir, "test-machine-b", &random).unwrap();
    assert_ne!(first.id, moved.id);
    assert_ne!(key.as_ref(), moved.revision_key(&dir, &random).unwrap().as_ref());
    let key_path = dir.join("host-revision.key");
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o077, 0);
    }
    #[cfg(windows)]
    {
        let stored = std::fs::read(&key_path).unwrap();
        assert!(stored.starts_with(b"dpapi-v1:"), "Windows key must be DPAPI-sealed");
        assert_ne!(stored.len(), 32, "Windows key must not be plaintext 32 bytes");
    }
    std::fs::write(&key_path, b"damaged").unwrap();
    assert!(moved.revision_key(&dir, &random).is_err());
    assert_eq!(std::fs::read(key_path).unwrap(), b"damaged");
    let path = dir.join("host.json");
    let doc: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(doc["previous"], first.id);
    let newer = br#"{"schemaVersion":2}"#;
    std::fs::write(&path, newer).unwrap();
    let refusal = identity::Identity::load(&dir, "test-machine-b", &random).err().unwrap();
    assert_eq!(refusal.code, ErrorCode::SchemaTooNew);
    assert_eq!(std::fs::read(path).unwrap(), newer);
    fixture(|api, engine, _| {
        let caps = expect(api.dispatch(engine, "GET", "/api/host/capabilities", "", AUTH, None), "200 OK");
        assert_eq!(caps["protocolMajor"], 1);
        assert_eq!(caps["protocolMinor"], 0);
        assert_eq!(caps["hostId"], HOST_ID);
        assert_eq!(caps["appVersion"], env!("CARGO_PKG_VERSION"));
        assert_eq!(caps["commit"], env!("HUB_GIT_HASH"));
        assert_eq!(caps["os"], if cfg!(windows) { "windows" } else { "linux" });
        assert!(!caps["zoneName"].as_str().unwrap().is_empty());
        assert!(caps["utcOffsetSeconds"].is_i64());
        assert_eq!(caps["limits"]["requestBodyBytes"], 65_536);
        assert_eq!(caps["features"]["cpuPinning"], cfg!(any(windows, target_os = "linux")));
        let systemd_headless = cfg!(all(target_os = "linux", feature = "headless"));
        assert_eq!(
            caps["features"]["serviceManager"],
            if systemd_headless { "systemd" } else { "none" }
        );
        assert_eq!(caps["features"]["unattended"], systemd_headless);
        assert_eq!(caps["operations"]["restartCountdownMinutes"], 1);
        assert!(caps["operations"].get("restore").is_none());
        for path in ["/api/host/1/unknown", "/api/host/2/profiles", "/api/host/1/capabilities"] {
            let body = expect(api.dispatch(engine, "GET", path, "", AUTH, None), "404 Not Found");
            assert_eq!(body.to_string(), r#"{"error":"not found"}"#);
        }
    });
}

#[cfg(windows)]
#[test]
fn plain_host_routes_name_the_windows_pipe() {
    let engine = engine();
    for path in ["/api/host/capabilities", "/api/host/1/profiles", "/api/host/1/missing"] {
        let body = error(
            serve(&engine, "GET", path, "", Some(AUTH), true, None).unwrap(),
            "421 Misdirected Request",
            "local_transport_required",
        );
        assert_eq!(body["socket"], crate::pipe_name::pipe_name().unwrap());
    }
}

#[test]
fn restricted_profile_settings_omit_admin_ids_and_tags_without_hiding_other_fields() {
    let server = Server {
        name: "Island".into(),
        admins: vec!["private-id".into()],
        admin_tags: "private-tag".into(),
        ..Server::default()
    };
    let mut full = profiles::settings_view(&server, true);
    let admins = full.as_object_mut().unwrap().remove("admin_lists").unwrap();
    assert_eq!(admins["admins"], json!(["private-id"]));
    assert_eq!(admins["admin_tags"], "private-tag");
    let restricted = profiles::settings_view(&server, false);
    assert_eq!(restricted, full);
    assert_eq!(restricted["identity_and_network"]["name"], "Island");
    assert!(!restricted.to_string().contains("private-"));
}

#[test]
fn profiles_keep_stable_ids_and_content_revisions() {
    fixture(|api, engine, _| {
        let first = expect(call(api, engine, "/profiles", Value::Null), "200 OK");
        let one = expect(call(api, engine, "/profiles/test-id", Value::Null), "200 OK");
        assert_eq!(first["hostId"], HOST_ID);
        assert_eq!(one["profile"], first["profiles"][0]);
        assert_eq!(one["profile"]["id"], "test-id");
        let revision = &one["profile"]["revisions"]["identity_and_network"];
        assert_eq!(revision.as_str().unwrap().len(), 64);
        engine.live()[0].state = State::Running;
        let live_changes = expect(call(api, engine, "/profiles/test-id", Value::Null), "200 OK");
        assert_eq!(&live_changes["profile"]["revisions"]["identity_and_network"], revision);
        engine.config().servers[0].name = "The Island".into();
        let edited = expect(call(api, engine, "/profiles/test-id", Value::Null), "200 OK");
        assert_ne!(&edited["profile"]["revisions"]["identity_and_network"], revision);
        error(call(api, engine, "/profiles/0", Value::Null), "404 Not Found", "server_not_found");
    });
}

#[test]
fn the_profile_list_says_how_long_a_countdown_has_left() {
    fixture(|api, engine, _| {
        let idle = expect(call(api, engine, "/profiles", Value::Null), "200 OK");
        assert!(idle["profiles"][0].get("countdownSeconds").is_none(), "{idle}");
        {
            let mut live = engine.live();
            live[0].state = State::Stopping;
            live[0].countdown = Some(754);
        }
        let counting = expect(call(api, engine, "/profiles", Value::Null), "200 OK");
        assert_eq!(counting["profiles"][0]["countdownSeconds"], 754, "{counting}");
    });
}

#[test]
fn lifecycle_writers_require_explicit_minutes_and_refuse_unknown_fields() {
    fixture(|api, engine, _| {
        for action in ["stop", "restart"] {
            let path = format!("/profiles/test-id/{action}");
            let base = json!({"hostId": HOST_ID, "requestId": "missing-minutes"});
            let body = error(call(api, engine, &path, base.clone()), "400 Bad Request", "invalid_request");
            assert_eq!(body["fields"], json!(["minutes"]));
            let mut unknown = base;
            unknown["minutes"] = json!(0);
            unknown["override"] = json!(true);
            let body = error(call(api, engine, &path, unknown), "400 Bad Request", "unknown_field");
            assert_eq!(body["fields"], json!(["override"]));
        }
        let mismatch = json!({"hostId": "another-host", "requestId": "wrong-host", "minutes": 0});
        error(
            call(api, engine, "/profiles/test-id/stop", mismatch),
            "409 Conflict",
            "host_mismatch",
        );
    });
}

#[test]
fn a_host_stop_or_restart_countdown_can_be_cancelled_by_its_job() {
    for (action, after) in [("stop", After::Nothing), ("restart", After::Restart)] {
        fixture(|api, engine, _| {
            // The desktop preference must not override a remote caller's explicit minutes.
            {
                let mut config = engine.config();
                config.stop_countdown = false;
                config.skip_countdown_if_empty = false;
                config.countdown_broadcast = false;
                config.countdown_chat = false;
            }
            engine.live()[0].state = State::Running;
            let started = expect(
                call(
                    api,
                    engine,
                    &format!("/profiles/test-id/{action}"),
                    json!({"hostId": HOST_ID, "requestId": "start-countdown", "minutes": 1}),
                ),
                "202 Accepted",
            );
            let id = started["jobId"].as_str().unwrap();
            let token = {
                let live = engine.live();
                assert!(live[0].stop_after == Some(after));
                live[0].cancel.clone()
            };
            let job = expect(call(api, engine, &format!("/jobs/{id}"), Value::Null), "200 OK");
            assert_eq!(job["job"]["state"], "running");
            assert_eq!(job["job"]["cancellableNow"], true);
            let cancelled = expect(
                call(
                    api,
                    engine,
                    &format!("/jobs/{id}/cancel"),
                    json!({"hostId": HOST_ID, "requestId": "cancel-countdown"}),
                ),
                "202 Accepted",
            );
            assert_eq!(cancelled["job"]["state"], "cancelled");
            assert!(token.load(std::sync::atomic::Ordering::Relaxed));
        });
    }
}

#[test]
fn a_host_stop_for_now_replaces_a_countdown_and_ends_its_job() {
    fixture(|api, engine, _| {
        engine.config().skip_countdown_if_empty = false;
        engine.live()[0].state = State::Running;
        let ask = |action: &str, request: &str, minutes: u32| {
            call(
                api,
                engine,
                &format!("/profiles/test-id/{action}"),
                json!({"hostId": HOST_ID, "requestId": request, "minutes": minutes}),
            )
        };
        let first = expect(ask("restart", "first", 1), "202 Accepted");
        for (action, request) in [("restart", "again"), ("stop", "later")] {
            let refused = error(ask(action, request, 1), "409 Conflict", "operation_refused");
            assert!(
                refused["message"].as_str().unwrap().contains("countdown is already running"),
                "{refused}"
            );
        }
        expect(ask("stop", "now", 0), "202 Accepted");
        assert!(engine.live()[0].stop_after == Some(After::Nothing) && !engine.live()[0].in_countdown);
        let job = expect(
            call(api, engine, &format!("/jobs/{}", first["jobId"].as_str().unwrap()), Value::Null),
            "200 OK",
        );
        assert_eq!(job["job"]["state"], "cancelled");
    });
}

#[test]
fn safety_stop_survives_request_write_failure() {
    fixture(|api, engine, _| {
        engine.live()[0].state = State::Starting;
        lock(&api.state)
            .db()
            .db
            .execute_batch("CREATE TEMP TRIGGER fail_request BEFORE INSERT ON requests BEGIN SELECT RAISE(FAIL, 'fixture'); END;")
            .unwrap();
        let input = json!({"hostId": HOST_ID, "requestId": "stop", "minutes": 0});
        error(
            call(api, engine, "/profiles/test-id/restart", input.clone()),
            "503 Service Unavailable",
            "state_unavailable",
        );
        assert_eq!(engine.live()[0].state, State::Starting);
        let body = expect(call(api, engine, "/profiles/test-id/stop", input), "202 Accepted");
        assert!(body["warning"].is_string());
        assert!(body["jobId"].is_null());
        assert_eq!(engine.live()[0].state, State::Stopping);
        engine.live()[0].state = State::Stopped;
    });
}

#[test]
fn safety_kill_survives_job_write_failure() {
    fixture(|api, engine, _| {
        engine.live()[0].state = State::Starting;
        let plan = preview(api, engine);
        lock(&api.state)
            .db()
            .db
            .execute_batch("CREATE TEMP TRIGGER fail_job BEFORE INSERT ON jobs BEGIN SELECT RAISE(FAIL, 'fixture'); END;")
            .unwrap();
        let body = expect(
            call(api, engine, "/profiles/test-id/kill/execute", execute(&plan, "kill")),
            "202 Accepted",
        );
        assert!(body["warning"].is_string());
        assert!(body["jobId"].is_null());
        assert!(engine.live()[0].exit_asked);
    });
}

#[test]
fn safety_job_write_failure_queues_an_unrecorded_line() {
    fixture(|api, engine, clock| {
        engine.live()[0].state = State::Starting;
        let plan = preview(api, engine);
        let audit = {
            let state = lock(&api.state);
            state
                .db()
                .db
                .execute_batch("CREATE TEMP TRIGGER fail_job BEFORE INSERT ON jobs BEGIN SELECT RAISE(FAIL, 'fixture'); END;")
                .unwrap();
            state.dir.join("host-audit.jsonl")
        };
        expect(
            call(api, engine, "/profiles/test-id/kill/execute", execute(&plan, "kill")),
            "202 Accepted",
        );
        lock(&api.state).refresh_stops(engine, clock).unwrap();
        let log = std::fs::read_to_string(audit).unwrap();
        assert_eq!(log.matches("\"outcome\":\"unrecorded\"").count(), 1, "{log}");
        assert!(
            log.lines()
                .any(|line| line.contains("\"operation\":\"force_stop\"") && line.contains("\"outcome\":\"unrecorded\"")),
            "{log}"
        );
    });
}

#[test]
fn safety_cancel_survives_cancel_write_failure() {
    fixture(|api, engine, _| {
        {
            let mut config = engine.config();
            config.skip_countdown_if_empty = false;
            config.countdown_broadcast = false;
            config.countdown_chat = false;
        }
        engine.live()[0].state = State::Running;
        let started = expect(
            call(
                api,
                engine,
                "/profiles/test-id/stop",
                json!({"hostId": HOST_ID, "requestId": "countdown", "minutes": 1}),
            ),
            "202 Accepted",
        );
        let id = started["jobId"].as_str().unwrap();
        let token = engine.live()[0].cancel.clone();
        lock(&api.state).db().db.execute_batch(
            "CREATE TEMP TRIGGER fail_cancel BEFORE UPDATE ON jobs WHEN NEW.state = 'cancelled' BEGIN SELECT RAISE(FAIL, 'fixture'); END;",
        ).unwrap();
        let body = expect(
            call(
                api,
                engine,
                &format!("/jobs/{id}/cancel"),
                json!({"hostId": HOST_ID, "requestId": "cancel"}),
            ),
            "202 Accepted",
        );
        assert!(body["warning"].is_string());
        assert!(body["jobId"].is_null());
        assert!(token.load(std::sync::atomic::Ordering::Relaxed));
        lock(&api.state).db().db.execute_batch("DROP TRIGGER fail_cancel").unwrap();
        let path = format!("/jobs/{id}");
        wait_until(|| expect(call(api, engine, &path, Value::Null), "200 OK")["job"]["state"] == "cancelled");
    });
}

fn wait_until(mut ready: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    while !ready() {
        assert!(std::time::Instant::now() < deadline, "stop worker did not finish");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn stop_records_completion_without_an_api_read() {
    let dir = own_dir("host-stop-completion");
    let clock = Arc::new(TestClock::new(1_000));
    let random = TestRandom::new(23);
    let engine = engine();
    let api = HostApi::open_with_key(&dir, HOST_ID.into(), b"fixture", &clock, &random, 2).unwrap();
    engine.live()[0].state = State::Starting;
    let started = expect(
        call(
            &api,
            &engine,
            "/profiles/test-id/stop",
            json!({"hostId": HOST_ID, "requestId": "stop", "minutes": 0}),
        ),
        "202 Accepted",
    );
    engine.live()[0].state = State::Stopped;
    let id = started["jobId"].as_str().unwrap();
    wait_until(|| lock(&api.state).db().job(id).unwrap().state == JobState::Succeeded);
    let log = std::fs::read_to_string(dir.join("host-audit.jsonl")).unwrap();
    assert!(
        log.lines()
            .any(|line| line.contains(id) && line.contains("\"outcome\":\"succeeded\"")),
        "{log}"
    );
}

#[test]
fn restart_reports_a_start_hold_and_a_scheduled_retry_as_failed() {
    for held in [true, false] {
        fixture(|api, engine, _| {
            engine.config().servers[0].folder = own_dir("host-restart-no-game").to_string_lossy().into_owned();
            engine.live()[0].state = State::Starting;
            let started = expect(
                call(
                    api,
                    engine,
                    "/profiles/test-id/restart",
                    json!({"hostId": HOST_ID, "requestId": "restart", "minutes": 0}),
                ),
                "202 Accepted",
            );
            if held {
                engine.config().servers[0].missing_secrets.push("fixture".into());
            }
            engine.live()[0].state = State::Stopped;
            let id = started["jobId"].as_str().unwrap();
            let path = format!("/jobs/{id}");
            wait_until(|| {
                let job = expect(call(api, engine, &path, Value::Null), "200 OK");
                match job["job"]["state"].as_str() {
                    Some("running") => false,
                    state => {
                        assert_eq!(state, Some("failed"), "start held: {held}");
                        true
                    }
                }
            });
            if !held {
                // The next try may be under way or over by now, so its note shows it was planned.
                wait_until(|| engine.live()[0].log.iter().any(|line| line.contains("tries again")));
            }
        });
    }
}

#[test]
fn restart_only_succeeds_once_a_new_generation_is_running() {
    fixture(|api, engine, _| {
        engine.live()[0].state = State::Starting;
        let started = expect(
            call(
                api,
                engine,
                "/profiles/test-id/restart",
                json!({"hostId": HOST_ID, "requestId": "restart", "minutes": 0}),
            ),
            "202 Accepted",
        );
        let id = started["jobId"].as_str().unwrap();
        let path = format!("/jobs/{id}");
        {
            let mut live = engine.live();
            live[0].run_generation += 1;
            live[0].state = State::Starting;
        }
        assert_eq!(expect(call(api, engine, &path, Value::Null), "200 OK")["job"]["state"], "running");
        engine.live()[0].state = State::Running;
        assert_eq!(expect(call(api, engine, &path, Value::Null), "200 OK")["job"]["state"], "succeeded");
    });
}

#[test]
fn reopens_audit_after_a_startup_failure() {
    let dir = own_dir("host-audit-reopen");
    let audit = dir.join("host-audit.jsonl");
    std::fs::create_dir(&audit).unwrap();
    let clock = Arc::new(TestClock::new(1_000));
    let random = TestRandom::new(23);
    let engine = engine();
    let api = HostApi::open_with_key(&dir, HOST_ID.into(), b"fixture", &clock, &random, 2).unwrap();
    let question = api.seed_question(&clock);
    let path = format!("/questions/{question}/answer");
    let mut body = json!({"hostId": HOST_ID, "requestId": "before", "choice": "leave_running"});
    error(
        call(&api, &engine, &path, body.clone()),
        "503 Service Unavailable",
        "audit_unavailable",
    );
    engine.live()[0].state = State::Starting;
    let plan = preview(&api, &engine);
    let killed = expect(
        call(&api, &engine, "/profiles/test-id/kill/execute", execute(&plan, "unrecorded")),
        "202 Accepted",
    );
    assert!(killed["warning"].is_string());
    std::fs::remove_dir(&audit).unwrap();
    body["requestId"] = json!("after");
    expect(call(&api, &engine, &path, body), "202 Accepted");
    let log = std::fs::read_to_string(audit).unwrap();
    assert!(
        log.lines()
            .any(|line| line.contains("force_stop") && line.contains("\"outcome\":\"unrecorded\"")),
        "{log}"
    );
}

#[test]
fn accepts_alternate_basic_encodings_as_the_same_caller() {
    fixture(|api, _, _| {
        assert_eq!(api.caller_id("Basic dTpwdw=="), api.caller_id("Basic dTpwdw"));
        assert_ne!(api.caller_id("Basic dTpwdw=="), api.caller_id("Basic dTpxdw=="));
        assert_eq!(api.caller_id(AUTH), api.caller_id(&format!("{AUTH}  ")));
    });
}

fn preview(api: &HostApi<'_>, engine: &Arc<Engine>) -> Value {
    expect(
        call(api, engine, "/profiles/test-id/kill/preview", json!({"hostId": HOST_ID})),
        "200 OK",
    )
}

fn execute(plan: &Value, id: &str) -> Value {
    json!({"hostId": HOST_ID, "requestId": id, "planId": plan["plan"]["id"]})
}

#[test]
fn kill_plan_is_stale_when_mod_reset_changes() {
    fixture(|api, engine, _| {
        engine.live()[0].state = State::Starting;
        let plan = preview(api, engine);
        engine.config().servers[0].reset_mods_on_restart = true;
        error(
            call(api, engine, "/profiles/test-id/kill/execute", execute(&plan, "changed-mods")),
            "409 Conflict",
            "plan_stale",
        );
    });
}

#[test]
fn revisions_include_saved_maps_launch_flags_mod_names_and_live_overrides() {
    fixture(|api, engine, _| {
        let before = engine.config().servers[0].clone();
        let revisions = |server: &Server| profiles::revisions(&api.revision_key, server);
        let original = revisions(&before);
        let mut server = before.clone();
        server.map = "Example".into();
        server.custom_map = true;
        let unsaved_map = revisions(&server);
        assert!(server.save_map().unwrap());
        assert_ne!(revisions(&server)["launch_and_map"], unsaved_map["launch_and_map"]);
        let before_launch = revisions(&server);
        server.force_respawn_dinos = true;
        assert_ne!(revisions(&server)["launch_and_map"], before_launch["launch_and_map"]);
        server.mod_names.insert(42, "Example".into());
        assert_ne!(revisions(&server)["mods"], original["mods"]);
        server.dynamic_override_id = "Example".into();
        let with_override = revisions(&server);
        assert_ne!(with_override["live_settings"], original["live_settings"]);
        server.dynamic_override_until = Some(42);
        assert_ne!(revisions(&server)["live_settings"], with_override["live_settings"]);
    });
}

#[test]
fn kill_reply_lost_after_commit_replays_one_effect_and_refuses_id_reuse() {
    fixture(|api, engine, _| {
        engine.live()[0].state = State::Starting;
        let path = "/profiles/test-id/kill/execute";
        let plan = preview(api, engine);
        assert_eq!(plan["plan"]["expiresAtMs"], 601_000);
        let body = execute(&plan, "lost-reply");
        let (status, dropped) = call(api, engine, path, body.clone());
        assert_eq!(status, "202 Accepted");
        assert!(engine.live()[0].exit_asked);
        engine.live()[0].exit_asked = false;
        let replay = expect(call(api, engine, path, body.clone()), "202 Accepted");
        assert_eq!(dropped, replay);
        assert!(!engine.live()[0].exit_asked, "replay issued the force stop again");
        let mut different = body;
        different["planId"] = json!("different-body");
        let refused = error(call(api, engine, path, different), "409 Conflict", "request_id_reused");
        assert_eq!(refused["fields"], json!(["requestId"]));
        let job = expect(
            call(api, engine, &format!("/jobs/{}", replay["jobId"].as_str().unwrap()), Value::Null),
            "200 OK",
        );
        assert_eq!(job["job"]["hostId"], HOST_ID);
        assert_eq!(job["job"]["cancellableNow"], false);
        assert!(job["job"]["createdMs"].is_i64());
    });
}

#[test]
fn kill_plans_bind_the_caller_expires_stale_and_only_work_once() {
    fixture(|api, engine, clock| {
        engine.live()[0].state = State::Starting;
        let path = "/profiles/test-id/kill/execute";
        let plan = preview(api, engine);
        error(
            request(api, engine, path, execute(&plan, "wrong-caller"), OTHER),
            "403 Forbidden",
            "plan_not_yours",
        );
        expect(call(api, engine, path, execute(&plan, "first")), "202 Accepted");
        error(call(api, engine, path, execute(&plan, "second")), "409 Conflict", "plan_used");
        let plan = preview(api, engine);
        clock.advance(600_000);
        error(call(api, engine, path, execute(&plan, "expired")), "410 Gone", "plan_expired");
        let plan = preview(api, engine);
        engine.live()[0].run_generation += 1;
        error(call(api, engine, path, execute(&plan, "stale")), "409 Conflict", "plan_stale");
        error(call(api, engine, path, execute(&plan, "stale-again")), "409 Conflict", "plan_used");
        let plan = preview(api, engine);
        engine.config().servers[0].name = "Changed after preview".into();
        error(
            call(api, engine, path, execute(&plan, "changed-profile")),
            "409 Conflict",
            "plan_stale",
        );
    });
}

#[test]
fn job_cancel_is_idempotent_and_enforces_the_no_cancel_point() {
    fixture(|api, engine, _| {
        {
            let mut config = engine.config();
            config.skip_countdown_if_empty = false;
            config.countdown_broadcast = false;
            config.countdown_chat = false;
        }
        engine.live()[0].state = State::Running;
        let started = expect(
            call(
                api,
                engine,
                "/profiles/test-id/stop",
                json!({"hostId": HOST_ID, "requestId": "countdown", "minutes": 1}),
            ),
            "202 Accepted",
        );
        let id = started["jobId"].as_str().unwrap();
        let path = format!("/jobs/{id}/cancel");
        let mut body = json!({"hostId": HOST_ID, "requestId": "cancel-one"});
        let first = expect(call(api, engine, &path, body.clone()), "202 Accepted");
        assert_eq!(first["jobId"], id);
        assert_eq!(first["job"]["state"], "cancelled");
        assert_eq!(expect(call(api, engine, &path, body.clone()), "202 Accepted"), first);
        body["requestId"] = json!("cancel-two");
        assert_eq!(expect(call(api, engine, &path, body.clone()), "202 Accepted"), first);
        wait_until(|| engine.live()[0].stop_after.is_none());
        engine.live()[0].state = State::Starting;
        let started = expect(
            call(
                api,
                engine,
                "/profiles/test-id/stop",
                json!({"hostId": HOST_ID, "requestId": "no-countdown", "minutes": 0}),
            ),
            "202 Accepted",
        );
        let sealed = started["jobId"].as_str().unwrap();
        body["requestId"] = json!("too-late");
        error(
            call(api, engine, &format!("/jobs/{sealed}/cancel"), body),
            "409 Conflict",
            "not_cancellable",
        );
        engine.live()[0].state = State::Stopped;
    });
}

#[test]
fn event_cursors_recover_from_a_gap_and_read_forward() {
    fixture(|api, engine, _| {
        let path = "/events?epoch=retired&sequence=0";
        let first = expect(call(api, engine, path, Value::Null), "200 OK");
        assert_eq!(first["kind"], "gap");
        assert_eq!(first["lowestSequence"], 1);
        assert_eq!(first["snapshot"]["profiles"][0]["id"], "test-id");
        let epoch = first["cursor"]["epoch"].as_str().unwrap();
        let resume = |sequence| format!("/events?epoch={epoch}&sequence={sequence}");
        api.seed_event(1);
        let lines = expect(call(api, engine, &resume(0), Value::Null), "200 OK");
        assert_eq!(lines["kind"], "lines");
        assert_eq!(lines["lines"][0]["sequence"], 1);
        api.seed_event(2);
        api.seed_event(3);
        let overrun = expect(call(api, engine, &resume(0), Value::Null), "200 OK");
        assert_eq!(overrun["kind"], "gap");
        assert_eq!(overrun["lowestSequence"], 2);
        assert_eq!(overrun["cursor"]["sequence"], 3);
        assert_eq!(expect(call(api, engine, &resume(3), Value::Null), "200 OK")["lines"], json!([]));
    });
}

#[test]
fn question_first_answer_wins_and_is_attributed() {
    fixture(|api, engine, clock| {
        let id = api.seed_question(clock);
        let pending = expect(call(api, engine, "/questions", Value::Null), "200 OK");
        assert_eq!(pending["questions"][0]["id"], id);
        assert_eq!(pending["questions"][0]["timeoutDefault"], "leave_running");
        assert_eq!(pending["questions"][0]["deadlineMs"], 2_000);
        let path = format!("/questions/{id}/answer");
        let first = expect(
            call(
                api,
                engine,
                &path,
                json!({"hostId": HOST_ID, "requestId": "first-answer", "choice": "leave_running"}),
            ),
            "202 Accepted",
        );
        assert!(first["jobId"].is_string());
        assert_eq!(first["answer"]["answeredAtMs"], 1_000);
        let operator = first["answer"]["operator"].as_str().unwrap();
        assert!(!operator.contains(AUTH.strip_prefix("Bearer ").unwrap()));
        let second = error(
            request(
                api,
                engine,
                &path,
                json!({"hostId": HOST_ID, "requestId": "another-answer", "choice": "force"}),
                OTHER,
            ),
            "409 Conflict",
            "question_answered",
        );
        assert!(second["message"].as_str().unwrap().contains(operator));
        assert_eq!(
            expect(call(api, engine, "/questions", Value::Null), "200 OK")["questions"],
            json!([])
        );
    });
}

#[test]
fn legacy_credentials_cannot_call_host_scoped_profile_or_mod_routes() {
    fixture(|api, engine, _| {
        let body = json!({"hostId": HOST_ID, "requestId": "legacy-host-1"}).to_string();
        for path in [
            "/api/host/1/profiles/test-id/folder",
            "/api/host/1/profiles/test-id/copy",
            "/api/host/1/profiles/test-id/move/preview",
            "/api/host/1/profiles/test-id/move/execute",
            "/api/host/1/profiles/test-id/mods/import",
            "/api/host/1/profiles/test-id/mods/delete-cache/preview",
            "/api/host/1/profiles/test-id/mods/delete-cache/execute",
        ] {
            let reply = api.dispatch_authenticated(engine, "POST", path, &body, Authentication::Legacy(AUTH), None);
            error(reply, "403 Forbidden", "permission_required");
        }
    });
}

/// What the capability document lists as refused is exactly what each operation's own request and each settings
/// field is refused for.
fn check_refusals(api: &HostApi<'_>, engine: &Arc<Engine>, auth: &dyn Fn() -> Authentication<'static>) -> Vec<String> {
    let send = |method: &str, path: &str, body: &str| {
        let (status, reply) = api.dispatch_authenticated(engine, method, path, body, auth(), None);
        (status == "403 Forbidden", reply)
    };
    let names = |list: &Value| -> Vec<String> { serde_json::from_value(list.clone()).unwrap() };
    let caps = send("GET", PROBE, "").1;
    let refused = names(&caps["refused"]["operations"]);
    for (operation, request) in operations() {
        assert_eq!(caps["operations"][operation], 1, "{operation}");
        let Some((method, path)) = request else { continue };
        let path = format!("{BASE}/{path}");
        assert!(Route::parse(method, &path).is_some(), "{operation}: {method} {path}");
        let (denied, reply) = send(method, &path, if method == "POST" { "{}" } else { "" });
        let hidden = reply["error"] == "not found";
        assert_eq!(refused.iter().any(|op| op == operation), denied || hidden, "{operation}: {reply}");
    }
    if refused.iter().any(|op| op == "profileEdit") {
        return refused;
    }
    let fields = names(&caps["refused"]["profileFields"]);
    let server = Server::default();
    let mut groups: Vec<(&str, Map<String, Value>)> = profiles::NON_SECRET_GROUPS
        .iter()
        .map(|group| (profiles::group_name(group), profiles::group_fields(&server, group)))
        .collect();
    groups.push(("passwords", profiles::password_states(&server)));
    for (group, values) in groups {
        for (field, value) in values {
            let edit = match (group, field.as_str()) {
                ("passwords", _) => json!({"value": null}),
                (_, "folder") => json!({"base": value, "value": std::env::temp_dir().to_string_lossy()}),
                (_, "name") => json!({"base": value, "value": "Named"}),
                _ => json!({"base": value, "value": value}),
            };
            let mut edits = Map::new();
            edits.insert(field.clone(), edit);
            let mut revisions = Map::new();
            revisions.insert(group.into(), json!({"baseRevision": "x", "fields": edits}));
            let body = json!({"hostId": HOST_ID, "requestId": format!("field-{field}"), "revisions": revisions}).to_string();
            // No such profile, so nothing is changed when the field itself is allowed.
            let (denied, reply) = send("POST", &format!("{BASE}/profiles/x/edit"), &body);
            assert_ne!(reply["error"], "invalid_request", "{field}: {reply}");
            assert_eq!(fields.contains(&field), denied, "{field}: {reply}");
        }
    }
    refused
}

/// A connected desktop greys what a server's tool access keeps from it by its own list, so that has to be what
/// these routes ask for.
#[cfg(feature = "desktop")]
#[test]
fn the_tool_access_a_desktop_expects_is_what_each_operation_asks_for() {
    use crate::remote_host::{NEED_CONTROL, NEED_WATCH};
    fixture(|api, engine, _| {
        let caps = expect(
            api.dispatch_authenticated(engine, "GET", PROBE, "", Authentication::Legacy(AUTH), None),
            "200 OK",
        );
        assert_eq!(caps["refused"]["byToolAccess"], true);
        let target = Server {
            endpoint: "target".into(),
            tool_access: crate::config::CONTROL,
            ..Default::default()
        };
        engine.config().servers.push(target);
        engine.live().push(Default::default());
        let (mut wrong, mut checked) = (Vec::new(), 0);
        for (operation, request) in operations() {
            let Some((method, path)) = request.filter(|(_, path)| path.starts_with("profiles/x/")) else {
                continue;
            };
            let needs = if NEED_CONTROL.contains(&operation) {
                2
            } else {
                u8::from(NEED_WATCH.contains(&operation))
            };
            // Without a real check id, applyCheckFix can't get as far as its fix.
            if method == "POST" && needs == 0 {
                continue;
            }
            let path = path
                .replacen("profiles/x/", "profiles/test-id/", 1)
                .replace("stats/x", "stats/live");
            let path = format!("{BASE}/{}", path.replace("/execute", "/preview"));
            let mut answers = Vec::new();
            for access in 0..=2 {
                engine.config().servers[0].tool_access = access;
                let mut body = match operation {
                    "applyCheckFix" => json!({"requestId": ""}),
                    "backupCreate" => json!({"requestId": "", "kind": "full"}),
                    "backupPlayerSearch" => json!({"query": "someone"}),
                    "backupRestore" => json!({"backupFileName": "none.zip", "scope": "world"}),
                    "backupTest" => json!({"fileName": "none.zip"}),
                    "iniEdit" => json!({"requestId": "", "file": "Game.ini", "baseRevision": "0".repeat(64), "content": ""}),
                    "modCopy" => json!({"targetProfileId": "target", "preview": true}),
                    "standardSave" => json!({"requestId": "", "baseRevision": "0", "action": "publish", "standard": {}}),
                    "backupUndoRestore" | "backupPrune" | "backupKeepWorld" | "wipe" => json!({}),
                    _ => json!({"requestId": ""}),
                };
                body["hostId"] = json!(HOST_ID);
                if body["requestId"].is_string() {
                    body["requestId"] = json!(format!("{operation}-{access}"));
                }
                let body = if method == "POST" { body.to_string() } else { String::new() };
                let (status, reply) = api.dispatch_authenticated(engine, method, &path, &body, Authentication::Legacy(AUTH), None);
                answers.push((status, reply["error"].to_string(), reply["message"].to_string()));
            }
            // Whatever full control is told is about the request, and anything else said before it is the access.
            let refused = |access: usize| {
                (answers[access].0.starts_with("403") || answers[access].0.starts_with("404")) && answers[access] != answers[2]
            };
            // Sharing a cluster's standard also needs Control of every member, which the page reads as `writable`.
            let control = if operation == "standardSave" { refused(1) } else { needs > 1 };
            if (refused(0), refused(1)) != (needs > 0, control) {
                wrong.push(format!("{operation} needs {needs}: {answers:?}"));
            }
            checked += 1;
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        assert!(checked >= NEED_CONTROL.len() + NEED_WATCH.len(), "{checked}");
    });
}

#[test]
fn the_capability_document_lists_what_the_web_password_is_refused() {
    fixture(|api, engine, _| {
        let refused = check_refusals(api, engine, &|| Authentication::Legacy(AUTH));
        for operation in [
            "appSettings",
            "profileCreate",
            "serverApiInstall",
            "backupFolderMove",
            "steamcmdSetup",
        ] {
            assert!(refused.iter().any(|op| op == operation), "{operation}: {refused:?}");
        }
        for operation in ["start", "stop", "backupRestore", "mods"] {
            assert!(!refused.iter().any(|op| op == operation), "{operation}: {refused:?}");
        }
    });
}

#[cfg(target_os = "linux")]
#[test]
fn the_capability_document_lists_what_each_access_key_is_refused() {
    use operators::Set::*;
    fixture(|api, engine, clock| {
        let dir = lock(&api.state).dir.clone();
        let now = chrono::Utc.timestamp_millis_opt(clock.now_ms()).unwrap();
        for (id, sets) in [
            ("read", vec![Read]),
            ("backups", vec![BackupList, BackupRestore]),
            ("configure", vec![Read, Configure]),
            ("host", vec![Read, Operate, Configure, Host]),
            (
                "full",
                vec![
                    Read,
                    Operate,
                    BackupList,
                    BackupDownload,
                    BackupVerify,
                    BackupRestore,
                    BackupPrune,
                    BackupWipe,
                    Configure,
                    Files,
                    Credentials,
                    Host,
                ],
            ),
        ] {
            let (_, token) = operators::mint(&dir, id.into(), sets, 1, id.into(), now).unwrap();
            let key = operators::authenticate(&dir, Some(&format!("Bearer {token}")), now).unwrap();
            let key: &'static operators::Key = Box::leak(Box::new(key));
            let refused = check_refusals(api, engine, &|| Authentication::Operator(key));
            if id == "full" {
                assert!(refused.iter().all(|op| op.starts_with("operatorKey")), "{refused:?}");
            }
        }
        assert!(check_refusals(api, engine, &|| Authentication::Socket(1000)).is_empty());
    });
}

#[test]
fn state_full_notice_is_delivered_on_events_stream() {
    fixture(|api, engine, _| {
        let initial = expect(call(api, engine, "/events", Value::Null), "200 OK");
        let epoch = initial["cursor"]["epoch"].as_str().unwrap();
        let seq = initial["cursor"]["sequence"].as_u64().unwrap();
        api.emit_state_full_notice(engine, "disk full");
        let reply = expect(
            call(api, engine, &format!("/events?epoch={epoch}&sequence={seq}"), Value::Null),
            "200 OK",
        );
        let lines = reply["lines"].as_array().unwrap();
        assert_eq!(lines.len(), 1, "{reply}");
        assert_eq!(lines[0]["value"]["kind"], "notice");
        assert_eq!(lines[0]["value"]["key"], "host-state-full");
        assert_eq!(lines[0]["value"]["message"], "disk full");
    });
}

impl HostApi<'_> {
    fn seed_event(&self, number: u32) {
        lock(&self.state).events.push(StreamId::Jobs, json!(number));
    }

    fn seed_question(&self, clock: &TestClock) -> String {
        use crate::host::questions::QuestionSpec;
        lock(&self.questions)
            .raise(QuestionSpec {
                server: "test-id".into(),
                choices: vec!["leave_running".into(), "force".into()],
                timeout_default: "leave_running".into(),
                deadline_ms: clock.now_ms() + 1_000,
                started_by: "automatic".into(),
            })
            .unwrap()
            .id
    }
}
