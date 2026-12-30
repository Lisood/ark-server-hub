use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};

use rcgen::PublicKeyData;
use rustls::pki_types::PrivatePkcs8KeyDer;

use super::*;

#[test]
fn automatic_app_refresh_preserves_idle_polling_and_wakes_on_changes_or_recovery() {
    assert!(Command::Load(APP_SETTINGS.into()).is_passive_read());
    assert!(!Command::Load("one".into()).is_passive_read());
    assert!(!View::default().save_command(APP_SETTINGS, None).is_passive_read());
    let mut view = View::default();
    let settings = json!({"settings":{"app":{"cli_enabled":true}},"revisions":{"app":"v1"}});
    assert!(view.finish_app_load(Ok(settings.clone())));
    assert!(!view.finish_app_load(Ok(settings.clone())));
    assert!(view.finish_app_load(Err("Timed out".into())));
    assert!(view.finish_app_load(Ok(settings)));
    assert_eq!(view.generation, 1);
}

#[test]
fn queued_saves_ignore_later_edits_and_recheck_the_original_selection() {
    let mut view = View {
        host_id: Some("host".into()),
        ..View::default()
    };
    view.settings.insert(
        "one".into(),
        json!({
            "settings": {"schedule": {"auto_update": false}}, "revisions": {"schedule": "r1"}
        }),
    );
    assert!(view.set_draft("one", "schedule", "auto_update", json!(true)));
    assert!(view.set_ini_draft("one", "Game.ini", "r2", "base", "mine"));
    let Command::Save(all) = view.save_command("one", None) else {
        panic!()
    };
    let Command::Save(file) = view.save_command("one", Some("Game.ini")) else {
        panic!()
    };
    assert_eq!(file, all[1..]);
    assert!(view.set_draft("one", "passwords", "admin_password", json!("later")));
    assert_eq!(view.drafts_for_save("one", None, &all), Some(vec![&all[0]]));
    assert!(view.still_pending(&file[0]));
    assert!(view.set_ini_draft("one", "Game.ini", "r2", "base", "next"));
    assert!(!view.still_pending(&file[0]));
    view.host_id = Some("other".into());
    assert!(view.drafts_for_save("one", None, &all).is_none());
    view.host_id = Some("host".into());
    assert!(view.set_draft("one", "schedule", "auto_update", json!(false)));
    assert!(view.drafts_for_save("one", None, &all).is_none());
}

#[test]
fn queued_dashboard_switch_ignores_later_fields_and_refuses_a_changed_or_discarded_draft() {
    let mut view = View {
        host_id: Some("host".into()),
        ..View::default()
    };
    view.settings.insert(
        "one".into(),
        json!({"settings": {"launch_and_map": {"cluster_id": "A"}, "schedule": {"auto_update": false, "auto_start": false, "skip_multi": false}},
               "revisions": {"schedule": "r1"}}),
    );
    assert!(view.set_draft("one", "schedule", "auto_update", json!(true)));
    let mut confirmed = DashboardSwitch {
        draft: view.drafts[0].clone(),
        cluster: Some("A".into()),
    };
    assert!(view.set_draft("one", "schedule", "auto_start", json!(true)));
    assert!(view.set_draft("one", INI_GROUP, "Game.ini", json!("later")));
    assert_eq!(view.drafts_for_save("one", Some(&confirmed), &[]), Some(vec![&confirmed.draft]));
    view.settings.get_mut("one").unwrap()["settings"]["launch_and_map"]["cluster_id"] = json!("B");
    assert!(view.drafts_for_save("one", Some(&confirmed), &[]).is_none());
    confirmed.cluster = None;
    assert_eq!(view.drafts_for_save("one", Some(&confirmed), &[]), Some(vec![&confirmed.draft]));
    assert_eq!(view.drafts_for_save("one", None, &view.drafts).unwrap().len(), 2);
    view.settings.get_mut("one").unwrap()["revisions"]["schedule"] = json!("r2");
    assert!(view.drafts_for_save("one", Some(&confirmed), &[]).is_none());
    view.settings.get_mut("one").unwrap()["revisions"]["schedule"] = json!("r1");
    view.drafts[0].value = json!(false);
    assert!(view.drafts_for_save("one", Some(&confirmed), &[]).is_none());
    view.drafts.remove(0);
    assert!(view.drafts_for_save("one", Some(&confirmed), &[]).is_none());
    assert_eq!(view.drafts.len(), 2);
    assert!(view.draft("one", "schedule", "auto_start").is_some());
    assert!(view.draft("one", INI_GROUP, "Game.ini").is_some());
}

const CAPS: &str = r#"{
    "protocolMajor":1,"protocolMinor":0,"hostId":"stub-host","appVersion":"9.9.9","commit":"test",
    "os":"linux","zoneName":"UTC","utcOffsetSeconds":0,
    "operations":{"profiles":1,"profileEdit":1,"start":1,"stop":1,"restart":1},
    "limits":{"requestBodyBytes":65536,"connections":32,"eventQueueCapacity":64,"streamHistoryLines":100},
    "features":{"firewallMethod":"none","gameConsoleWindow":false,"cpuPinning":false,"elevation":false,
        "certificateStore":false,"serviceManager":"systemd","unattended":true}
}"#;

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("remote-host-{}", request_id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

type Handler = dyn Fn(&str, &Value) -> Option<(u16, Value)> + Send + Sync;

struct Stub {
    address: String,
    pin: String,
    seen: Arc<Mutex<Vec<(String, Value)>>>,
}

impl Stub {
    fn seen(&self, line: &str) -> Vec<Value> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(l, _)| l == line)
            .map(|(_, body)| body.clone())
            .collect()
    }
}

/// A pinned TLS host that answers each request with `handler`, or drops the connection unanswered on None.
fn stub(handler: impl Fn(&str, &Value) -> Option<(u16, Value)> + Send + Sync + 'static) -> Stub {
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = rcgen::CertificateParams::new(vec!["stub.example".to_owned()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    let pin = crate::secure::to_hex(ring::digest::digest(&ring::digest::SHA256, &key.subject_public_key_info()).as_ref());
    let config = Arc::new(
        rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.der().clone()], PrivatePkcs8KeyDer::from(key.serialize_der()).into())
            .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("https://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let handler: Arc<Handler> = Arc::new(handler);
    std::thread::spawn(move || {
        for tcp in listener.incoming().flatten() {
            let Ok(conn) = rustls::ServerConnection::new(config.clone()) else {
                continue;
            };
            let mut tls = rustls::StreamOwned::new(conn, tcp);
            let Some((line, body)) = read_request(&mut tls) else { continue };
            log.lock().unwrap().push((line.clone(), body.clone()));
            if let Some((status, reply)) = handler(&line, &body) {
                let text = reply.to_string();
                let _ = write!(
                    tls,
                    "HTTP/1.1 {status} Stub\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                );
                tls.conn.send_close_notify();
                let _ = tls.flush();
            }
        }
    });
    Stub { address, pin, seen }
}

fn read_request(stream: &mut impl Read) -> Option<(String, Value)> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut length = 0;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).ok()? == 0 || header == "\r\n" {
            break;
        }
        if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().ok()?;
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    let line = line.trim_end().strip_suffix(" HTTP/1.1").unwrap_or_default().to_owned();
    Some((line, serde_json::from_slice(&body).unwrap_or(Value::Null)))
}

fn profiles() -> Value {
    json!({"profiles": [{"hostId": "stub-host", "id": "one", "name": "The Island", "map": "TheIsland_WP", "state": "running", "playersOnline": 2}]})
}

fn caps() -> Value {
    serde_json::from_str(CAPS).unwrap()
}

/// Answers the probe and the list, and hands every other request to `rest`.
fn host(rest: impl Fn(&str, &Value) -> Option<(u16, Value)> + Send + Sync + 'static) -> Stub {
    stub(move |line, body| match line {
        "GET /api/host/capabilities" => Some((200, caps())),
        "GET /api/host/1/profiles" => Some((200, profiles())),
        _ => rest(line, body),
    })
}

fn saved(address: &str) -> SavedHost {
    SavedHost::new("Box", address, "operator-key-fixture").expect("the OS seals the key")
}

fn session(stub: &Stub, dir: &Dir) -> Session {
    let session = Session::start(saved(&stub.address), dir.0.clone(), Arc::new(|| {}));
    session.send(Command::Trust(stub.pin.clone()));
    session
}

fn wait_for(session: &Session, what: &str, done: impl Fn(&View) -> bool) {
    let until = Instant::now() + Duration::from_secs(20);
    while Instant::now() < until {
        if done(&lock(&session.view)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for {what}: {:?}", lock(&session.view).machine);
}

#[test]
fn a_failing_live_host_goes_stale_then_reconnects_with_backoff_and_recovers() {
    let start = Instant::now();
    let mut machine = Machine::default();
    assert_eq!(machine.conn, Conn::Connecting);
    assert_eq!(machine.next_poll(start), Some(start));
    machine.answered(start);
    assert!(machine.conn.is_live());
    assert_eq!(machine.conn.reason(start, machine.last_ok), None);

    machine.failed(Failure::NoAnswer("timed out".into()), start);
    assert_eq!(machine.conn, Conn::Stale { since: start });
    let later = start + Duration::from_secs(75);
    assert_eq!(machine.conn.words(later), "No answer, values from 75 s ago");
    assert!(machine
        .conn
        .reason(later, machine.last_ok)
        .unwrap()
        .contains("The host stopped answering 75 s ago"));
    machine.failed(Failure::NoAnswer("timed out".into()), start);
    machine.failed(Failure::NoAnswer("timed out".into()), start);
    let Conn::Reconnecting { next_try, .. } = machine.conn.clone() else {
        panic!("{:?}", machine.conn)
    };
    assert_eq!(next_try, start + backoff(3));
    assert_eq!(machine.next_poll(start), Some(next_try));
    assert_eq!(machine.conn.words(start), "Not reached, next try in 8 s");
    assert!(machine
        .conn
        .reason(start, machine.last_ok)
        .unwrap()
        .contains("Not reached, next try in 8 s, values from 0 s ago"));
    assert_eq!(machine.conn.words(start + backoff(3)), "Not reached, trying again now");
    for _ in 0..20 {
        machine.failed(Failure::NoAnswer("timed out".into()), start);
    }
    assert_eq!(machine.next_poll(start), Some(start + BACKOFF_MAX));

    machine.answered(start);
    assert!(machine.conn.is_live());
    machine.failed(Failure::RateLimited(Duration::from_secs(30)), start);
    assert_eq!(machine.next_poll(start), Some(start + Duration::from_secs(30)));
    machine.failed(Failure::Refused, start);
    assert!(matches!(machine.conn, Conn::NotRunning { .. }));
    assert!(machine.conn.words(start).starts_with("Not answering, next try in "));

    // These wait for the person: no retry is planned.
    for conn in [
        Conn::Denied("no".into()),
        Conn::CertificateChanged("new key".into()),
        Conn::HostChanged("other".into()),
        Conn::Incompatible("old".into()),
        Conn::HostNewer,
        Conn::KeyUnreadable,
        Conn::WatchOnly,
        Conn::Refused("no".into()),
        Conn::NeedsTrust { fingerprint: "ab".into() },
    ] {
        machine.failed(Failure::Final(conn), start);
        assert_eq!(machine.next_poll(start), None, "{:?}", machine.conn);
        assert!(machine.conn.reason(start, None).is_some());
        assert!(machine.conn.ended(), "{:?}", machine.conn);
    }
}

#[test]
fn each_refusal_becomes_the_state_that_says_what_to_do() {
    let error = |exit, code: &str| host_client::Error::new(exit, code, "why");
    for (error, short) in [
        (error(4, "unauthorized"), "Key not accepted"),
        (error(4, "watch_only"), "Key can only watch"),
        (error(4, "forbidden"), "Refused"),
        (error(5, "pin_mismatch"), "Fingerprint changed"),
        (error(5, "host_changed"), "Different Hub"),
        (error(7, "too many wrong passwords, try again later"), "Too many wrong keys"),
    ] {
        match classify(&error) {
            Failure::Final(conn) => assert_eq!(conn.short(), short, "{error:?}"),
            other => panic!("{error:?}: {other:?}"),
        }
    }
    // A host that is merely busy is no wrong key, and a lockout runs out by itself.
    assert_eq!(
        classify(&error(7, "too_many_connections")),
        Failure::RateLimited(Duration::from_secs(60))
    );
    let start = Instant::now();
    let mut machine = Machine::default();
    let next_try = start + Duration::from_secs(60);
    machine.failed(Failure::Final(Conn::LockedOut { next_try }), start);
    assert_eq!(machine.next_poll(start), Some(next_try));
    assert!(!machine.conn.ended());
    // One refused request on a working connection is that request's answer.
    assert_eq!(classify_request(&error(4, "forbidden")), Failure::Answered("why".into()));
}

#[test]
fn a_watch_only_key_is_never_taken_for_an_old_hub() {
    let dir = Dir::new();
    let stub = stub(|line, _| match line {
        "GET /api/host/capabilities" => Some((403, json!({"error": "watch_only", "message": "No"}))),
        // Nothing else it says can hide the refusal.
        _ => Some((500, json!({"error": "internal", "message": "No"}))),
    });
    let session = session(&stub, &dir);
    wait_for(&session, "the refusal", |view| view.machine.conn.ended());
    assert_eq!(lock(&session.view).machine.conn, Conn::WatchOnly);
    session.stop(Duration::from_secs(5));
}

/// What a Windows host keeps from its web page password, as its capabilities say it.
fn guarded() -> Value {
    json!({"operations": ["modProfiles"], "profileFields": ["extra_args", "backup_dir"]})
}

#[test]
fn what_the_host_keeps_to_itself_is_never_sent_and_holds_nothing_else_back() {
    let dir = Dir::new();
    let stub = stub(move |line, body| match line {
        "GET /api/host/capabilities" => {
            let mut caps = caps();
            caps["operations"]["modProfiles"] = json!(1);
            caps["refused"] = guarded();
            Some((200, caps))
        }
        "GET /api/host/1/profiles" => Some((200, profiles())),
        "GET /api/host/1/profiles/one?include=settings" => Some((
            200,
            json!({"profile": {"id": "one",
                "settings": {"launch_and_map": {"extra_args": "-old"}, "identity_and_network": {"session_name": "Base"}},
                "revisions": {"launch_and_map": "r1", "identity_and_network": "r1"}}}),
        )),
        "POST /api/host/1/profiles/one/edit" => {
            assert!(!body.to_string().contains("extra_args"), "{body}");
            Some((200, json!({"hostId": "stub-host", "jobId": "job-1"})))
        }
        _ => None,
    });
    let session = session(&stub, &dir);
    wait_for(&session, "settings", |view| view.settings.contains_key("one"));
    {
        let mut view = lock(&session.view);
        assert!(view.refuses("modProfiles") && !view.has_operation("modProfiles"));
        assert_eq!(
            view.operation_refusal("modProfiles", "Box").as_deref(),
            Some("Do this on Box itself.")
        );
        assert_eq!(
            view.operation_refusal("updateServer", "Box").as_deref(),
            Some("Box needs a newer Ark Server Hub for this.")
        );
        assert_eq!(view.field_refusal("extra_args", "Box").as_deref(), Some("Do this on Box itself."));
        assert_eq!(view.field_refusal("session_name", "Box"), None);
        // One edit from before the host said so, and one it takes.
        assert!(view.set_draft("one", "launch_and_map", "extra_args", json!("-new")));
        assert!(view.set_draft("one", "identity_and_network", "session_name", json!("Mine")));
        assert_eq!(view.refused_drafts("one").count(), 1);
    }
    let save = lock(&session.view).save_command("one", None);
    session.send(save);
    wait_for(&session, "the other edit saved", |view| {
        view.draft("one", "identity_and_network", "session_name").is_none()
    });
    // The refused edit is still the person's to read, copy or discard.
    assert!(lock(&session.view).draft("one", "launch_and_map", "extra_args").is_some());
    let posts = stub
        .seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(line, _)| line.starts_with("POST"))
        .count();
    assert_eq!(posts, 1);
    session.stop(Duration::from_secs(5));
}

#[test]
fn a_change_to_what_the_key_may_do_is_noticed_after_a_refusal() {
    let dir = Dir::new();
    let reads = Arc::new(AtomicUsize::new(0));
    let counted = reads.clone();
    let stub = stub(move |line, _| match line {
        "GET /api/host/capabilities" => {
            let mut caps = caps();
            if counted.fetch_add(1, Ordering::SeqCst) > 0 {
                caps["refused"] = json!({"operations": ["start"], "profileFields": []});
            }
            Some((200, caps))
        }
        "GET /api/host/1/profiles" => Some((200, profiles())),
        "POST /api/host/1/profiles/one/start" => Some((403, json!({"error": "forbidden", "message": "No"}))),
        _ => Some((404, json!({"error": "not_found", "message": "No"}))),
    });
    let session = session(&stub, &dir);
    wait_for(&session, "live", |view| view.machine.conn.is_live());
    assert!(lock(&session.view).has_operation("start"));
    session.send(Command::Call(Call {
        profile: Some("one".into()),
        label: "Start The Island on Box".into(),
        operation: "start",
        path: "/api/host/1/profiles/one/start".into(),
        body: json!({}),
    }));
    wait_for(&session, "the refusal learned", |view| view.refuses("start"));
    assert!(
        lock(&session.view).machine.conn.is_live(),
        "one refusal is not the end of the connection"
    );
    session.stop(Duration::from_secs(5));
}

#[test]
fn an_unchanged_live_host_is_read_every_20_seconds_until_something_changes() {
    let start = Instant::now();
    let mut machine = Machine::default();
    machine.answered(start);
    assert_eq!(machine.next_poll(start), Some(start + POLL));
    machine.quiet = QUIET_POLLS;
    assert_eq!(machine.next_poll(start), Some(start + IDLE_POLL));
    machine.failed(Failure::NoAnswer("timed out".into()), start);
    assert_eq!(
        machine.next_poll(start),
        Some(start + POLL),
        "a host gone stale is tried again soon"
    );
}

#[test]
fn a_read_that_finds_the_same_asks_for_no_frame_and_reads_slow_down() {
    let dir = Dir::new();
    let listed = json!({"profiles": [{"hostId": "stub-host", "id": "one", "name": "The Island", "map": "TheIsland_WP",
        "state": "running", "playersOnline": 2, "revisions": {"settings": "r1"}}]});
    let stub = stub(move |line, _| match line {
        "GET /api/host/capabilities" => Some((200, caps())),
        "GET /api/host/1/profiles" => Some((200, listed.clone())),
        "GET /api/host/1/profiles/one?include=settings" => Some((
            200,
            json!({"profile": {"id": "one", "settings": {}, "revisions": {"settings": "r1"}}}),
        )),
        _ => None,
    });
    let frames = Arc::new(AtomicUsize::new(0));
    let counted = frames.clone();
    let session = Session::start(
        saved(&stub.address),
        dir.0.clone(),
        Arc::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
        }),
    );
    session.send(Command::Trust(stub.pin.clone()));
    wait_for(&session, "settings loaded", |view| view.settings.contains_key("one"));
    std::thread::sleep(Duration::from_millis(500));
    let (drawn, reads) = (frames.load(Ordering::SeqCst), stub.seen("GET /api/host/1/profiles").len());
    // However long two more reads take on a busy PC.
    wait_for(&session, "two reads that found the same", |view| {
        view.machine.quiet >= 2 && stub.seen("GET /api/host/1/profiles").len() >= reads + 2
    });
    assert_eq!(frames.load(Ordering::SeqCst), drawn, "reads that found the same asked for no frame");
    assert!(session.stop(Duration::from_secs(5)));
}

#[test]
fn host_answers_map_to_the_connection_states_in_words() {
    let error = |exit: u8, body: Value| classify(&host_client::Error { exit, body });
    assert!(matches!(
        error(8, json!({"error": "pin_mismatch", "message": "m"})),
        Failure::Final(Conn::CertificateChanged(_))
    ));
    assert!(matches!(
        error(10, json!({"error": "host_changed"})),
        Failure::Final(Conn::HostChanged(_))
    ));
    assert_eq!(
        error(9, json!({"error": "trust_required", "fingerprint": "ab"})),
        Failure::Final(Conn::NeedsTrust { fingerprint: "ab".into() })
    );
    assert!(matches!(
        error(4, json!({"error": "unauthorized"})),
        Failure::Final(Conn::Denied(_))
    ));
    assert!(matches!(
        error(1, json!({"error": "unsupported"})),
        Failure::Final(Conn::Incompatible(_))
    ));
    assert_eq!(
        error(7, json!({"error": "rate_limited", "retryAfter": "12"})),
        Failure::RateLimited(Duration::from_secs(12))
    );
    for (header, seconds) in [("0", 1), ("18446744073709551615", 86_400)] {
        assert_eq!(
            error(7, json!({"error": "rate_limited", "retryAfter": header})),
            Failure::RateLimited(Duration::from_secs(seconds))
        );
    }
    assert_eq!(error(1, json!({"error": "remote_connection", "refused": true})), Failure::Refused);
    assert!(matches!(error(5, json!({"error": "timeout"})), Failure::NoAnswer(_)));
    assert!(matches!(error(1, json!({"error": "remote_connection"})), Failure::NoAnswer(_)));
}

#[test]
fn a_named_host_is_never_replaced_by_this_pc() {
    let mut list = HostList::default();
    assert_eq!(choose_target(None, None, &list), Target::ThisPc);
    // Not saved: still that host, which then shows "No saved host is named".
    assert_eq!(choose_target(Some("missing"), None, &list), Target::Remote("missing".into()));
    assert_eq!(choose_target(None, Some("missing"), &list), Target::Remote("missing".into()));
    list.hosts.push(saved("https://box.lan:8443"));
    list.last_used = Some("Box".into());
    assert_eq!(choose_target(None, None, &list), Target::Remote("Box".into()));
    assert_eq!(
        choose_target(Some("https://BOX.lan:8443"), None, &list),
        Target::Remote("Box".into())
    );
    assert_eq!(choose_target(Some("this-pc"), Some("Box"), &list), Target::ThisPc);
    assert_eq!(choose_target(Some("Box"), Some("this-pc"), &list), Target::Remote("Box".into()));
}

#[test]
fn saved_hosts_keep_the_key_sealed_and_refuse_a_newer_file() {
    let dir = Dir::new();
    let mut list = HostList::default();
    list.hosts.push(saved("https://box.lan:8443"));
    list.save(&dir.0).unwrap();
    let text = std::fs::read_to_string(dir.0.join(HOSTS_FILE)).unwrap();
    assert!(!text.contains("operator-key-fixture"), "{text}");
    let back = HostList::load(&dir.0).unwrap();
    assert_eq!(back.hosts[0].key().as_deref(), Some("operator-key-fixture"));
    std::fs::write(dir.0.join(HOSTS_FILE), r#"{"version": 2, "hosts": []}"#).unwrap();
    assert!(HostList::load(&dir.0).unwrap_err().contains("newer version"));
}

fn loaded_view() -> View {
    let mut view = View {
        host_id: Some("stub-host".into()),
        ..View::default()
    };
    view.servers = vec![RemoteServer {
        id: "one".into(),
        name: "The Island".into(),
        map: String::new(),
        state: "running".into(),
        players: 0,
    }];
    view.settings.insert(
        "one".into(),
        json!({"settings": {"identity_and_network": {"session_name": "Base", "port": 7777}, "passwords": {"rcon_password": "set"}},
            "revisions": {"identity_and_network": "r1", "passwords": "p1"}}),
    );
    view
}

#[test]
fn malformed_profile_replies_cannot_remove_servers_or_reset_settings() {
    assert!(checked_profiles(&json!({"profiles":[]})).unwrap().is_empty());
    assert_eq!(checked_profiles(&profiles()).unwrap().len(), 1);
    for invalid in [
        json!({}),
        json!({"profiles":[{"id":"a"},{}]}),
        json!({"profiles":[{"id":"a"},{"id":"a"}]}),
        json!({"profiles":[{"id":"@app"}]}),
    ] {
        assert!(checked_profiles(&invalid).is_err());
    }
    let mut view = loaded_view();
    let original = view.settings["one"].clone();
    view.saves.insert("one".into(), SaveState::Saved);
    for bad in [
        json!({}),
        json!({"profile":{"id":"one"}}),
        json!({"profile":{"id":"two","settings":{}}}),
    ] {
        view.finish_profile_load("one", Ok(bad));
        assert_eq!(view.settings["one"], original);
        assert!(view.profile_load_errors.contains_key("one"));
        assert_eq!(view.saves["one"], SaveState::Saved);
    }
    assert!(view.finish_profile_load("one", Ok(json!({"profile":{"id":"one","settings":{"schedule":{}}}}))));
    assert!(view.profile_load_errors.is_empty());
}

#[test]
fn discarding_restored_edits_keeps_new_fields_and_values_changed_this_session() {
    let mut view = loaded_view();
    view.set_draft("one", "identity_and_network", "session_name", json!("Earlier"));
    view.set_draft("one", "identity_and_network", "port", json!(7778));
    view.set_ini_draft("one", "Game.ini", "r1", "", "before");
    view.restore_drafts(view.drafts.clone());
    view.set_draft("one", "identity_and_network", "session_name", json!("Now"));
    view.set_draft("one", "passwords", "rcon_password", json!("new"));
    view.set_ini_draft("one", "Game.ini", "r1", "", "after");
    view.discard_earlier_drafts();
    assert_eq!(view.drafts.len(), 3);
    assert!(view.draft("one", "identity_and_network", "port").is_none());
}

#[test]
fn an_unreadable_shared_draft_file_is_left_intact() {
    let dir = Dir::new();
    let path = dir.0.join(DRAFTS_FILE);
    std::fs::write(&path, b"{").unwrap();
    assert!(store_drafts(&dir.0, "stub-host", &[]).is_err());
    let stub = host(|_, _| None);
    let session = session(&stub, &dir);
    wait_for(&session, "live", |v| v.machine.conn.is_live());
    session.send(Command::PersistDrafts);
    wait_for(&session, "draft warning", |v| v.draft_write_failed && v.draft_read_failed);
    assert_eq!(std::fs::read(&path).unwrap(), b"{");
    std::fs::remove_file(&path).unwrap();
    session.send(Command::PersistDrafts);
    wait_for(&session, "draft retry", |v| !v.draft_write_failed);
    session.stop(Duration::from_secs(2));
}

#[test]
fn private_ini_drafts_never_persist_either_copy() {
    let dir = Dir::new();
    let mut view = loaded_view();
    let private = "[Settings]\r;ServerAdminPassword=private-value";
    for (base, value) in [(private, "Port=1"), ("Port=1", private)] {
        assert!(view.set_ini_draft("one", "Game.ini", "r1", base, value));
        assert!(view.ini_storage("one", "Game.ini").unwrap().contains("Closing the Hub loses it"));
        assert!(!view.drafts.is_empty());
        store_drafts(&dir.0, "stub-host", &view.drafts).unwrap();
        assert!(!std::fs::read_to_string(dir.0.join(DRAFTS_FILE)).unwrap().contains("private-value"));
        view.drafts.clear();
    }
    assert!(view.set_ini_draft("one", "Game.ini", "r1", "Port=1", "Port=2"));
    assert_eq!(view.ini_storage("one", "Game.ini"), Some("Saving your unsaved changes on this PC"));
    store_drafts(&dir.0, "stub-host", &view.drafts).unwrap();
    assert_eq!(load_drafts(&dir.0, "stub-host"), view.drafts);
}

#[test]
fn drafts_are_kept_per_host_and_server_without_passwords() {
    let dir = Dir::new();
    let mut view = loaded_view();
    assert!(view.set_draft("one", "identity_and_network", "session_name", json!("Mine")));
    // A password typed on a host's screen is drafted in memory, with no base, and never reaches the file.
    assert!(view.set_draft("one", "passwords", "rcon_password", json!("secret")));
    let password = view.draft("one", "passwords", "rcon_password").cloned().expect("drafted");
    assert_eq!((password.base, password.base_revision.as_str()), (Value::Null, "p1"));
    view.drafts.retain(|d| d.group != "passwords");
    view.set_draft("one", "passwords", "rcon_password", json!("secret"));
    // Typing the old value back leaves nothing to save.
    assert!(view.set_draft("one", "identity_and_network", "port", json!(7778)));
    assert!(view.set_draft("one", "identity_and_network", "port", json!(7777)));
    assert_eq!(view.drafts.len(), 2);
    let other = Draft {
        host_id: "other-host".into(),
        ..view.drafts[0].clone()
    };
    store_drafts(&dir.0, "other-host", std::slice::from_ref(&other)).unwrap();
    store_drafts(&dir.0, "stub-host", &view.drafts).unwrap();
    let text = std::fs::read_to_string(dir.0.join(DRAFTS_FILE)).unwrap();
    assert!(!text.contains("secret"));
    view.drafts.retain(|d| d.group != "passwords");
    assert_eq!(load_drafts(&dir.0, "stub-host"), view.drafts);
    assert_eq!(load_drafts(&dir.0, "other-host"), vec![other]);
    let draft = &view.drafts[0];
    assert_eq!(
        (draft.base_revision.as_str(), &draft.base, &draft.value),
        ("r1", &json!("Base"), &json!("Mine"))
    );
}

#[test]
fn a_conflict_keeps_the_draft_shows_both_values_and_never_resends() {
    let mut view = loaded_view();
    view.set_draft("one", "identity_and_network", "session_name", json!("Mine"));
    let conflict = json!({"error": "revision_conflict", "groups": [{"group": "identity_and_network", "baseRevision": "r1",
        "currentRevision": "r2", "fields": [{"field": "session_name", "current": "Theirs", "lastChange": {"operator": "key:abc", "atMs": 5}}]}]});
    mark_conflicts(&mut view, "one", &conflict);
    let draft = view.draft("one", "identity_and_network", "session_name").unwrap().clone();
    assert_eq!(draft.value, json!("Mine"));
    assert_eq!(
        draft.conflict,
        Some(Theirs {
            value: json!("Theirs"),
            by: "key:abc".into(),
            at_ms: Some(5),
            revision: "r2".into()
        })
    );
    view.keep_mine("one", "session_name");
    let draft = view.draft("one", "identity_and_network", "session_name").unwrap();
    assert_eq!(
        (draft.base.clone(), draft.base_revision.as_str(), draft.conflict.is_none()),
        (json!("Theirs"), "r2", true)
    );
    mark_conflicts(&mut view, "one", &conflict);
    view.use_theirs("one", "session_name");
    assert!(view.drafts.is_empty());
}

#[test]
fn screens_follow_the_hosts_features_not_this_pcs() {
    let linux = caps()["features"].clone();
    assert!(field_unsupported("cpu_mask", &linux).is_some());
    assert!(field_unsupported("firewall_rule", &linux).is_some());
    assert_eq!(field_unsupported("session_name", &linux), None);
    let windows = json!({"firewallMethod": "windows_firewall", "cpuPinning": true});
    assert_eq!(field_unsupported("cpu_mask", &windows), None);
    assert_eq!(field_unsupported("firewall_rule", &windows), None);
}

#[test]
fn closing_names_unsaved_edits_and_unanswered_commands() {
    let mut view = loaded_view();
    assert!(view.close_blockers().is_empty());
    view.set_draft("one", "identity_and_network", "session_name", json!("Mine"));
    view.commands.push(CommandRecord {
        request_id: "r".into(),
        label: "Stop The Island".into(),
        outcome: Outcome::Unknown,
        ended: None,
        said: None,
        profile: "one".into(),
        operation: "stop",
        restore_plan: None,
        path: String::new(),
        body: Value::Null,
    });
    assert_eq!(
        view.close_blockers(),
        vec![
            "Unsaved edits to The Island: session name".to_string(),
            "Stop The Island: not known whether it was done".into()
        ]
    );
}

#[test]
fn first_contact_waits_for_the_key_to_be_confirmed_then_goes_live() {
    let dir = Dir::new();
    let stub = host(|_, _| None);
    let session = Session::start(saved(&stub.address), dir.0.clone(), Arc::new(|| {}));
    wait_for(&session, "trust question", |view| {
        matches!(view.machine.conn, Conn::NeedsTrust { .. })
    });
    assert_eq!(
        lock(&session.view).machine.conn,
        Conn::NeedsTrust {
            fingerprint: stub.pin.clone()
        }
    );
    assert!(stub.seen.lock().unwrap().is_empty(), "nothing is sent before the key is confirmed");
    session.send(Command::Trust(stub.pin.clone()));
    wait_for(&session, "live", |view| view.machine.conn.is_live());
    let view = lock(&session.view);
    assert_eq!((view.servers[0].name.as_str(), view.os.as_str()), ("The Island", "linux"));
    drop(view);
    assert!(session.stop(Duration::from_secs(5)));
}

#[test]
fn a_changed_key_is_refused_before_anything_is_sent() {
    let dir = Dir::new();
    let stub = host(|_, _| None);
    let authority = stub.address.trim_start_matches("https://");
    let pins = dir.0.join("host-pins");
    std::fs::create_dir_all(&pins).unwrap();
    let name = crate::secure::to_hex(ring::digest::digest(&ring::digest::SHA256, authority.as_bytes()).as_ref());
    std::fs::write(pins.join(&name), "a".repeat(64)).unwrap();
    // On Linux the pin store takes only an owner-only folder and a 0600 pin, as it makes them itself.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&pins, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(pins.join(&name), std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let session = Session::start(saved(&stub.address), dir.0.clone(), Arc::new(|| {}));
    wait_for(&session, "certificate changed", |view| {
        matches!(view.machine.conn, Conn::CertificateChanged(_))
    });
    assert!(stub.seen.lock().unwrap().is_empty());
    session.stop(Duration::from_secs(5));
}

#[test]
fn a_host_nobody_answers_at_says_so_and_shows_no_servers() {
    let dir = Dir::new();
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let session = Session::start(saved(&format!("https://127.0.0.1:{port}")), dir.0.clone(), Arc::new(|| {}));
    wait_for(&session, "not running", |view| matches!(view.machine.conn, Conn::NotRunning { .. }));
    assert!(lock(&session.view).servers.is_empty());
    session.stop(Duration::from_secs(5));
}

#[test]
fn an_unanswered_stop_reads_outcome_unknown_and_is_only_looked_up_on_request() {
    let dir = Dir::new();
    let stops = Arc::new(AtomicUsize::new(0));
    let counted = stops.clone();
    let stub = host(move |line, _| {
        (line == "POST /api/host/1/profiles/one/stop" && counted.fetch_add(1, Ordering::SeqCst) > 0)
            .then(|| (202, json!({"hostId": "stub-host", "jobId": "job-1"})))
    });
    let session = session(&stub, &dir);
    wait_for(&session, "live", |view| view.machine.conn.is_live());
    session.send(Command::Call(Call {
        profile: Some("one".into()),
        label: "Stop The Island".into(),
        operation: "stop",
        path: "/api/host/1/profiles/one/stop".into(),
        body: json!({"minutes": 5}),
    }));
    wait_for(&session, "outcome unknown", |view| {
        view.commands.first().is_some_and(|c| c.outcome == Outcome::Unknown) && view.machine.conn.is_live()
    });
    // Further polls never send it again.
    session.send(Command::Retry);
    session.send(Command::Retry);
    wait_for(&session, "polls", |_| stub.seen("GET /api/host/1/profiles").len() >= 4);
    assert_eq!(stub.seen("POST /api/host/1/profiles/one/stop").len(), 1);
    let request = lock(&session.view).commands[0].request_id.clone();
    session.send(Command::CheckOutcome(request.clone()));
    wait_for(&session, "accepted", |view| {
        view.commands[0].outcome == Outcome::Accepted { job: Some("job-1".into()) }
    });
    let sent = stub.seen("POST /api/host/1/profiles/one/stop");
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0], sent[1], "the lookup carries the same request id and body");
    assert_eq!(sent[0]["requestId"], json!(request));
    assert_eq!(
        (sent[0]["hostId"].clone(), sent[0]["minutes"].clone()),
        (json!("stub-host"), json!(5))
    );
    session.stop(Duration::from_secs(5));
}

#[test]
fn a_check_refused_for_access_says_nothing_about_the_first_try() {
    let dir = Dir::new();
    let tries = Arc::new(AtomicUsize::new(0));
    let counted = tries.clone();
    // The first answer is lost after the host did it, and access is lowered before anyone asks again.
    let stub = host(move |line, _| {
        (line == "POST /api/host/1/profiles/one/stop" && counted.fetch_add(1, Ordering::SeqCst) > 0).then(|| {
            let message = "This needs Control of this server.";
            (403, json!({"error": "permission_required", "message": message}))
        })
    });
    let session = session(&stub, &dir);
    wait_for(&session, "live", |view| view.machine.conn.is_live());
    let stop = || Call {
        profile: Some("one".into()),
        label: "Stop The Island".into(),
        operation: "stop",
        path: "/api/host/1/profiles/one/stop".into(),
        body: json!({"minutes": 5}),
    };
    session.send(Command::Call(stop()));
    wait_for(&session, "outcome unknown", |view| {
        view.commands.first().is_some_and(|c| c.outcome == Outcome::Unknown) && view.machine.conn.is_live()
    });
    let request = lock(&session.view).commands[0].request_id.clone();
    session.send(Command::CheckOutcome(request));
    // A new command after it is refused the ordinary way, and shows the check has been answered.
    session.send(Command::Call(stop()));
    wait_for(
        &session,
        "the refusal",
        |view| matches!(view.commands.get(1), Some(CommandRecord { outcome: Outcome::Failed(why), .. }) if why.contains("needs Control")),
    );
    assert_eq!(tries.load(Ordering::SeqCst), 3);
    assert_eq!(lock(&session.view).commands[0].outcome, Outcome::Unknown);
    session.stop(Duration::from_secs(5));
}

#[test]
fn a_console_commands_answer_is_kept_for_that_servers_console() {
    let dir = Dir::new();
    let stub = stub(|line, body| match line {
        "GET /api/host/capabilities" => {
            let mut caps = caps();
            caps["operations"]["rcon"] = json!(1);
            Some((200, caps))
        }
        "GET /api/host/1/profiles" => Some((200, profiles())),
        "POST /api/host/1/profiles/one/rcon" => Some((
            200,
            match body["command"].as_str().unwrap() {
                "ListPlayers" => json!({"jobId": "j", "response": "No Players Connected", "responseComplete": true}),
                "GetGameLog" => json!({"jobId": "k", "response": "a long", "responseComplete": false}),
                _ => json!({"jobId": "l", "response": null, "warning": "The command was sent, but nothing came back"}),
            },
        )),
        _ => None,
    });
    let session = session(&stub, &dir);
    wait_for(&session, "live", |view| view.machine.conn.is_live());
    for command in ["ListPlayers", "GetGameLog", "SaveWorld"] {
        session.send(Command::Call(Call {
            profile: Some("one".into()),
            label: format!("Send \"{command}\""),
            operation: "rcon",
            path: "/api/host/1/profiles/one/rcon".into(),
            body: json!({"command": command}),
        }));
    }
    wait_for(&session, "every answer", |view| view.answers.len() == 3);
    let answers = std::mem::take(&mut lock(&session.view).answers);
    let expected = [
        ["> ListPlayers", "No Players Connected"],
        ["> GetGameLog", "a long [incomplete reply]"],
        ["> SaveWorld", "The command was sent, but nothing came back"],
    ];
    for ((profile, _, lines), expected) in answers.iter().zip(expected) {
        assert_eq!((profile.as_str(), [lines[0].as_str(), lines[1].as_str()]), ("one", expected));
    }
    session.stop(Duration::from_secs(5));
}

#[test]
fn a_settings_copy_keeps_what_the_host_says_it_did() {
    let dir = Dir::new();
    let summary = "Game settings copied to Center. Island has no Game.ini, so that file stayed as it was.";
    let stub = stub(move |line, _| match line {
        "GET /api/host/capabilities" => {
            let mut caps = caps();
            caps["operations"]["settingsCopy"] = json!(1);
            Some((200, caps))
        }
        "GET /api/host/1/profiles" => Some((200, profiles())),
        "POST /api/host/1/profiles/one/settings-copy" => Some((202, json!({"hostId": "stub-host", "jobId": "j", "summary": summary}))),
        _ => None,
    });
    let session = session(&stub, &dir);
    wait_for(&session, "live", |view| view.machine.conn.is_live());
    session.send(Command::Call(Call {
        profile: Some("one".into()),
        label: "Copy the settings".into(),
        operation: "settingsCopy",
        path: "/api/host/1/profiles/one/settings-copy".into(),
        body: json!({"targetProfileId": "two"}),
    }));
    wait_for(&session, "the answer", |view| {
        matches!(
            view.commands.first(),
            Some(CommandRecord {
                outcome: Outcome::Accepted { .. },
                ..
            })
        )
    });
    assert_eq!(lock(&session.view).commands[0].said.as_deref(), Some(summary));
    session.stop(Duration::from_secs(5));
}

#[test]
fn a_removal_is_followed_until_the_host_says_how_it_ended() {
    let dir = Dir::new();
    let reads = Arc::new(AtomicUsize::new(0));
    let counted = reads.clone();
    let stub = stub(move |line, body| match line {
        "GET /api/host/capabilities" => {
            let mut caps = caps();
            caps["operations"]["profileRemove"] = json!(1);
            caps["operations"]["wipe"] = json!(1);
            caps["operations"]["jobs"] = json!(1);
            Some((200, caps))
        }
        "GET /api/host/1/profiles" => Some((200, profiles())),
        "POST /api/host/1/profiles/one/wipe/execute" => Some((202, json!({"hostId": "stub-host", "jobId": body["planId"]}))),
        "POST /api/host/1/profiles/one/remove/execute" => Some((202, json!({"hostId": "stub-host", "jobId": body["planId"]}))),
        "GET /api/host/1/jobs/held" => {
            let job = if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                json!({"id": "held", "state": "running"})
            } else {
                json!({"id": "held", "state": "failed", "message": "Close the programs using D:/ark"})
            };
            Some((200, json!({"job": job})))
        }
        "GET /api/host/1/jobs/gone" => Some((200, json!({"job": {"id": "gone", "state": "succeeded"}}))),
        "GET /api/host/1/jobs/older" => Some((200, json!({"job": {"id": "older", "state": "failed"}}))),
        "GET /api/host/1/jobs/lost" => Some((404, json!({"error": "job_not_found", "message": "No job has that id"}))),
        "GET /api/host/1/jobs/restarted" => Some((200, json!({"job": {"id": "restarted", "state": "unknown"}}))),
        _ => None,
    });
    let session = session(&stub, &dir);
    wait_for(&session, "live", |view| view.machine.conn.is_live());
    for plan in ["held", "gone", "older", "lost", "restarted"] {
        session.send(Command::Call(Call {
            profile: Some("one".into()),
            label: "Remove The Island and delete its files".into(),
            operation: "profileRemove",
            path: "/api/host/1/profiles/one/remove/execute".into(),
            body: json!({"planId": plan}),
        }));
    }
    wait_for(&session, "every end", |view| {
        view.commands.len() == 5 && view.commands.iter().all(|c| c.ended.is_some())
    });
    let ended: Vec<_> = lock(&session.view).commands.iter().map(|c| c.ended.clone().unwrap()).collect();
    assert_eq!(ended[0], Err("Close the programs using D:/ark".into()));
    assert_eq!(ended[1], Ok(()));
    assert!(ended[2].as_ref().is_err_and(|why| why.contains("delete it by hand")), "{ended:?}");
    for lost in &ended[3..] {
        assert!(lost.as_ref().is_err_and(|why| why.contains("can't tell")), "{ended:?}");
    }
    assert!(lock(&session.view).machine.conn.is_live(), "a lost job is no lost connection");
    // As for a wipe, whose host answers before the backup it makes first.
    reads.store(0, Ordering::SeqCst);
    for plan in ["held", "gone", "older", "lost", "restarted"] {
        session.send(Command::Call(Call {
            profile: Some("one".into()),
            label: "Wipe The Island".into(),
            operation: "wipe",
            path: "/api/host/1/profiles/one/wipe/execute".into(),
            body: json!({"planId": plan}),
        }));
    }
    wait_for(&session, "every wipe's end", |view| {
        view.commands.len() == 10 && view.commands.iter().all(|c| c.ended.is_some())
    });
    assert!(reads.load(Ordering::SeqCst) > 1, "one still going on is read again");
    let ended: Vec<_> = lock(&session.view).commands[5..].iter().map(|c| c.ended.clone().unwrap()).collect();
    assert_eq!(ended[..2], [Err("Close the programs using D:/ark".into()), Ok(())]);
    assert!(ended[2].as_ref().is_err_and(|why| why.contains("The wipe failed")), "{ended:?}");
    for lost in &ended[3..] {
        assert!(
            lost.as_ref().is_err_and(|why| why.contains("whether the wipe finished")),
            "{ended:?}"
        );
    }
    session.stop(Duration::from_secs(5));
}

#[test]
fn checking_on_a_request_the_host_is_still_at_work_on_does_not_call_it_refused() {
    let dir = Dir::new();
    let tries = Arc::new(AtomicUsize::new(0));
    let counted = tries.clone();
    let stub = stub(move |line, _| match line {
        "GET /api/host/capabilities" => {
            let mut caps = caps();
            caps["operations"]["wipe"] = json!(1);
            Some((200, caps))
        }
        "GET /api/host/1/profiles" => Some((200, profiles())),
        // As a host from before wipes ran as jobs, whose first answer this PC stopped waiting for.
        "POST /api/host/1/profiles/one/wipe/execute" => match counted.fetch_add(1, Ordering::SeqCst) {
            1 => Some((
                409,
                json!({"error": "request_in_progress", "message": "The request already started"}),
            )),
            _ => Some((
                202,
                json!({"hostId": "stub-host", "jobId": "j", "result": "wiped", "backupKept": true}),
            )),
        },
        _ => None,
    });
    let session = session(&stub, &dir);
    wait_for(&session, "live", |view| view.machine.conn.is_live());
    session.send(Command::Call(Call {
        profile: Some("one".into()),
        label: "Wipe The Island".into(),
        operation: "wipe",
        path: "/api/host/1/profiles/one/wipe/execute".into(),
        body: json!({"planId": "p"}),
    }));
    wait_for(&session, "the older host's own answer", |view| {
        view.commands.first().is_some_and(|c| c.ended == Some(Ok(())))
    });
    let request = {
        let mut view = lock(&session.view);
        let command = &mut view.commands[0];
        (command.outcome, command.ended, command.body) = (Outcome::Unknown, None, json!({"planId": "p"}));
        command.request_id.clone()
    };
    session.send(Command::CheckOutcome(request.clone()));
    wait_for(&session, "the check", |_| tries.load(Ordering::SeqCst) == 2);
    session.send(Command::CheckOutcome(request));
    wait_for(&session, "the end", |view| {
        assert!(
            !matches!(view.commands[0].outcome, Outcome::Failed(_)),
            "{:?}",
            view.commands[0].outcome
        );
        view.commands[0].ended == Some(Ok(()))
    });
    session.stop(Duration::from_secs(5));
}

#[test]
fn a_rate_limited_command_stops_queued_reads_until_retry() {
    let dir = Dir::new();
    let stub = host(|line, _| match line {
        "POST /api/host/1/profiles/one/stop" => Some((429, json!({"error": "rate_limited", "retryAfter": "60"}))),
        _ => None,
    });
    let session = session(&stub, &dir);
    wait_for(&session, "live", |v| v.machine.conn.is_live());
    let polls = stub.seen("GET /api/host/1/profiles").len();
    session.send(Command::Call(Call {
        profile: Some("one".into()),
        label: "Stop".into(),
        operation: "stop",
        path: "/api/host/1/profiles/one/stop".into(),
        body: json!({}),
    }));
    session.send(Command::Read {
        key: "queued".into(),
        operation: "profiles",
        path: "/api/host/1/profiles".into(),
    });
    wait_for(&session, "queued read handled", |v| v.reads.contains_key("queued"));
    assert!(matches!(lock(&session.view).machine.conn, Conn::Reconnecting { .. }));
    assert_eq!(stub.seen("GET /api/host/1/profiles").len(), polls);
    assert!(session.stop(Duration::from_secs(5)));
}

#[test]
fn an_unanswered_save_survives_a_denied_lookup_and_reports_the_eventual_conflict() {
    let dir = Dir::new();
    let edits = AtomicUsize::new(0);
    let stub = host(move |line, _| match line {
        "GET /api/host/1/profiles/one?include=settings" => Some((
            200,
            json!({"profile": {
                "id": "one", "settings":{"identity_and_network":{"session_name":"Base"}}, "revisions":{"identity_and_network":"r1"}
            }}),
        )),
        "POST /api/host/1/profiles/one/edit" => match edits.fetch_add(1, Ordering::SeqCst) {
            0 => None,
            1 => Some((401, json!({"error":"unauthorized","message":"Revoked key"}))),
            _ => Some((
                409,
                json!({"error":"revision_conflict","groups":[{
                    "group":"identity_and_network","currentRevision":"r2","fields":[{"field":"session_name","current":"Theirs"}]
                }]}),
            )),
        },
        _ => None,
    });
    let session = session(&stub, &dir);
    wait_for(&session, "settings loaded", |v| v.settings.contains_key("one"));
    assert!(lock(&session.view).set_draft("one", "identity_and_network", "session_name", json!("Mine")));
    session.send(lock(&session.view).save_command("one", None));
    wait_for(&session, "unanswered save", |v| {
        v.commands.first().is_some_and(|c| c.outcome == Outcome::Unknown)
    });
    let request = lock(&session.view).commands[0].request_id.clone();
    session.send(Command::Retry);
    session.send(Command::CheckOutcome(request.clone()));
    wait_for(&session, "denied lookup", |v| matches!(v.machine.conn, Conn::Denied(_)));
    assert_eq!(lock(&session.view).commands[0].outcome, Outcome::Unknown);
    // An already queued click must not discard the unresolved request while offline.
    session.send(Command::CheckOutcome(request.clone()));
    session.send(Command::Retry);
    session.send(Command::CheckOutcome(request));
    wait_for(&session, "conflict", |v| v.drafts.first().is_some_and(|d| d.conflict.is_some()));
    let sent = stub.seen("POST /api/host/1/profiles/one/edit");
    assert_eq!(sent.len(), 3);
    assert!(sent.iter().all(|body| *body == sent[0]));
    assert!(lock(&session.view).commands[0].body.is_null());
    assert!(session.stop(Duration::from_secs(5)));
}

#[test]
fn a_save_conflict_keeps_the_draft_until_keep_mine_and_a_second_save() {
    let dir = Dir::new();
    let edits = Arc::new(AtomicUsize::new(0));
    let counted = edits.clone();
    let stub = host(move |line, _| match line {
        "GET /api/host/1/profiles/one?include=settings" => Some((
            200,
            json!({"profile": {"id": "one", "settings": {"identity_and_network": {"session_name": "Base"}},
                "revisions": {"identity_and_network": "r1"}}}),
        )),
        "POST /api/host/1/profiles/one/edit" if counted.fetch_add(1, Ordering::SeqCst) == 0 => Some((
            409,
            json!({"error": "revision_conflict", "message": "Settings changed since editing began", "groups": [{
                "group": "identity_and_network", "baseRevision": "r1", "currentRevision": "r2",
                "fields": [{"field": "session_name", "current": "Theirs", "lastChange": {"operator": "key:abc", "atMs": 5}}]}]}),
        )),
        "POST /api/host/1/profiles/one/edit" => Some((200, json!({"hostId": "stub-host", "jobId": "job-2"}))),
        _ => None,
    });
    let session = session(&stub, &dir);
    wait_for(&session, "live", |view| view.machine.conn.is_live());
    session.send(Command::Load("one".into()));
    wait_for(&session, "settings", |view| view.settings.contains_key("one"));
    assert!(lock(&session.view).set_draft("one", "identity_and_network", "session_name", json!("Mine")));
    session.send(Command::PersistDrafts);
    session.send(lock(&session.view).save_command("one", None));
    wait_for(&session, "conflict", |view| {
        matches!(view.saves.get("one"), Some(SaveState::NotSaved(_)))
    });
    {
        let view = lock(&session.view);
        let draft = view.draft("one", "identity_and_network", "session_name").unwrap();
        assert_eq!(draft.value, json!("Mine"));
        assert_eq!(draft.conflict.as_ref().map(|t| t.value.clone()), Some(json!("Theirs")));
    }
    assert_eq!(load_drafts(&dir.0, "stub-host").len(), 1, "the draft stays on disk");
    // A marked field is not sent until the person chooses.
    session.send(lock(&session.view).save_command("one", None));
    session.send(Command::Retry);
    wait_for(&session, "poll", |_| stub.seen("GET /api/host/1/profiles").len() >= 3);
    assert_eq!(edits.load(Ordering::SeqCst), 1);
    lock(&session.view).keep_mine("one", "session_name");
    session.send(lock(&session.view).save_command("one", None));
    wait_for(&session, "saved", |view| view.saves.get("one") == Some(&SaveState::Saved));
    let sent = stub.seen("POST /api/host/1/profiles/one/edit");
    assert_eq!(
        sent[1]["revisions"],
        json!({"identity_and_network": {"baseRevision": "r2", "fields": {"session_name": {"base": "Theirs", "value": "Mine"}}}})
    );
    assert!(lock(&session.view).drafts.is_empty());
    assert!(session.stop(Duration::from_secs(5)));
    assert!(load_drafts(&dir.0, "stub-host").is_empty());
}

#[test]
fn an_edit_saved_at_once_is_there_again_when_the_hub_stops_before_the_answer() {
    let settings = || {
        json!({"profile": {"id": "one", "settings": {"schedule": {"auto_update": false, "skip_multi": false}},
            "revisions": {"schedule": "r1"}}})
    };
    for from_dashboard in [false, true] {
        let dir = Dir::new();
        let answer = Arc::new(AtomicUsize::new(0));
        let held = answer.clone();
        let slow = host(move |line, _| match line {
            "GET /api/host/1/profiles/one?include=settings" => Some((200, settings())),
            "POST /api/host/1/profiles/one/edit" => {
                while held.load(Ordering::SeqCst) == 0 {
                    std::thread::sleep(Duration::from_millis(5));
                }
                None
            }
            _ => None,
        });
        let first = session(&slow, &dir);
        wait_for(&first, "settings", |view| view.settings.contains_key("one"));
        // As a page sends them: the edit, then Save before the edit was due to be written.
        assert!(lock(&first.view).set_draft("one", "schedule", "auto_update", json!(true)));
        first.send(Command::PersistDrafts);
        let save = {
            let view = lock(&first.view);
            if from_dashboard {
                Command::SaveSwitch(Box::new(DashboardSwitch {
                    draft: view.drafts[0].clone(),
                    cluster: None,
                }))
            } else {
                view.save_command("one", None)
            }
        };
        first.send(save);
        wait_for(&first, "the save on its way", |_| {
            !slow.seen("POST /api/host/1/profiles/one/edit").is_empty()
        });
        assert!(!first.stop(Duration::ZERO), "the answer is still out");

        let again = host(move |line, _| (line == "GET /api/host/1/profiles/one?include=settings").then(|| (200, settings())));
        let second = session(&again, &dir);
        wait_for(&second, "live", |view| view.machine.conn.is_live());
        let kept = lock(&second.view).draft("one", "schedule", "auto_update").map(|d| d.value.clone());
        assert_eq!(kept, Some(json!(true)), "from_dashboard: {from_dashboard}");
        answer.store(1, Ordering::SeqCst);
        assert!(first.stop(Duration::from_secs(20)));
        assert!(second.stop(Duration::from_secs(5)));
    }
}

/// A stub Windows host whose one server gives tools `access`, and which answers everything it is asked.
fn tool_host(access: u64, os: &'static str, says: Option<bool>) -> Stub {
    stub(move |line, _| match line {
        "GET /api/host/capabilities" => {
            let mut caps = caps();
            caps["os"] = json!(os);
            for operation in NEED_WATCH.iter().chain(NEED_CONTROL) {
                caps["operations"][*operation] = json!(1);
            }
            if let Some(says) = says {
                caps["refused"] = json!({"operations": [], "profileFields": [], "byToolAccess": says});
            }
            Some((200, caps))
        }
        "GET /api/host/1/profiles" => Some((200, profiles())),
        "GET /api/host/1/profiles/one?include=settings" => Some((
            200,
            json!({"profile": {"id": "one", "settings": {"identity_and_network": {"tool_access": access}},
                "revisions": {"identity_and_network": "r1"}}}),
        )),
        _ => Some((200, json!({"hostId": "stub-host", "jobId": "job-1"}))),
    })
}

#[test]
fn a_servers_tool_access_is_answered_here_in_the_hosts_words() {
    const HIDDEN: u64 = 0;
    const WATCH: u64 = 1;
    const CONTROL: u64 = 2;
    for (access, os, says, read, change) in [
        (HIDDEN, "windows", Some(true), Some(HIDDEN_SERVER), Some(HIDDEN_SERVER)),
        (WATCH, "windows", Some(true), None, Some(NEEDS_CONTROL)),
        (CONTROL, "windows", Some(true), None, None),
        // Every key of a Windows host from before it said so obeys them, and a Linux operator key never does.
        (HIDDEN, "windows", None, Some(HIDDEN_SERVER), Some(HIDDEN_SERVER)),
        (HIDDEN, "linux", None, None, None),
        (HIDDEN, "linux", Some(false), None, None),
    ] {
        let dir = Dir::new();
        let stub = tool_host(access, os, says);
        let session = session(&stub, &dir);
        wait_for(&session, "settings", |view| view.settings.contains_key("one"));
        session.send(Command::Read {
            key: "backups:one".into(),
            operation: "backups",
            path: "/api/host/1/profiles/one/backups".into(),
        });
        session.send(Command::Preview {
            key: "plan".into(),
            operation: "backupRestore",
            path: "/api/host/1/profiles/one/backups/restore/preview".into(),
            body: json!({}),
        });
        session.send(Command::Call(Call {
            profile: Some("one".into()),
            label: "Back up".into(),
            operation: "backupCreate",
            path: "/api/host/1/profiles/one/backups/create".into(),
            body: json!({}),
        }));
        assert!(lock(&session.view).set_ini_draft("one", "Game.ini", "r1", "[A]\nb=1\n", "[A]\nb=2\n"));
        let save = lock(&session.view).save_command("one", None);
        session.send(save);
        wait_for(&session, "every answer", |view| {
            matches!(view.saves.get("one"), Some(SaveState::Saved | SaveState::NotSaved(_)))
        });
        {
            let view = lock(&session.view);
            let said = |key: &str| view.reads[key].result.as_ref().err().map(String::as_str);
            assert_eq!(said("backups:one"), read, "{access} {os} {says:?}");
            assert_eq!(said("plan"), change, "{access} {os} {says:?}");
            let refused = |outcome: &Outcome| match outcome {
                Outcome::Failed(why) => Some(why.clone()),
                _ => None,
            };
            assert_eq!(refused(&view.commands[0].outcome).as_deref(), change, "{access} {os} {says:?}");
            let kept = change.map(|why| SaveState::NotSaved(why.into())).unwrap_or(SaveState::Saved);
            assert_eq!(view.saves.get("one"), Some(&kept), "{access} {os} {says:?}");
        }
        let asked = |line: &str| !stub.seen(line).is_empty();
        assert_eq!(asked("GET /api/host/1/profiles/one/backups"), read.is_none());
        assert_eq!(asked("POST /api/host/1/profiles/one/backups/restore/preview"), change.is_none());
        assert_eq!(asked("POST /api/host/1/profiles/one/backups/create"), change.is_none());
        assert_eq!(asked("POST /api/host/1/profiles/one/ini"), change.is_none());
        session.stop(Duration::from_secs(5));
    }
}

/// A Hub socket in a private folder that answers each request line with `handler`, as hubd's does.
#[cfg(target_os = "linux")]
fn socket_hub(dir: &Dir, handler: impl Fn(&Value) -> (u16, Value) + Send + 'static) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let folder = dir.0.join("run");
    std::fs::create_dir(&folder).unwrap();
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = folder.join("control.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut line = String::new();
            if BufReader::new(&stream).read_line(&mut line).is_err() {
                continue;
            }
            let request: Value = serde_json::from_str(&line).unwrap_or_default();
            let (status, body) = handler(&request);
            let _ = writeln!(stream, "{}", json!({"v": 1, "status": status, "body": body}));
        }
    });
    path
}

#[cfg(target_os = "linux")]
#[test]
fn linux_desktop_reaches_this_pcs_hub_over_its_socket() {
    let dir = Dir::new();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let socket = socket_hub(&dir, move |request| {
        log.lock().unwrap().push(request.clone());
        match (request["method"].as_str(), request["path"].as_str()) {
            (Some("GET"), Some("/api/host/capabilities")) => (200, caps()),
            (Some("GET"), Some("/api/host/1/profiles")) => (200, profiles()),
            (Some("GET"), Some("/api/host/1/profiles/one?include=settings")) => (
                200,
                json!({"hostId": "stub-host", "profile": {"id": "one", "settings": {"identity_and_network": {"session_name": "Base"}}}}),
            ),
            (Some("POST"), Some("/api/host/1/profiles/one/start")) => (202, json!({"hostId": "stub-host", "jobId": "job-9"})),
            _ => (404, json!({"error": "not found"})),
        }
    });
    let session = Session::start_with_socket(HostRef::LocalSocket, dir.0.clone(), Arc::new(|| {}), socket);
    wait_for(&session, "live over the socket", |view| {
        view.machine.conn.is_live() && view.settings.contains_key("one")
    });
    assert_eq!(
        lock(&session.view).settings["one"]["settings"]["identity_and_network"]["session_name"],
        "Base"
    );
    assert_eq!(lock(&session.view).os, "linux");
    session.send(Command::Call(Call {
        profile: Some("one".into()),
        label: "Start The Island on This PC".into(),
        operation: "start",
        path: "/api/host/1/profiles/one/start".into(),
        body: json!({}),
    }));
    wait_for(&session, "accepted", |view| {
        view.commands
            .first()
            .is_some_and(|c| c.outcome == Outcome::Accepted { job: Some("job-9".into()) })
    });
    session.stop(Duration::from_secs(5));
    let seen = seen.lock().unwrap();
    let start = seen.iter().find(|r| r["path"] == "/api/host/1/profiles/one/start").expect("sent");
    assert_eq!(
        (start["source"].as_str(), start["body"]["hostId"].as_str()),
        (Some("cli"), Some("stub-host"))
    );
    assert!(start["body"]["requestId"].as_str().is_some_and(|id| id.len() == 32));
    assert!(start["client"].as_str().is_some_and(|c| c.starts_with("Ark Server Hub desktop")));
}

#[cfg(target_os = "linux")]
#[test]
fn linux_desktop_says_when_the_hub_service_is_not_running_or_not_allowed() {
    let dir = Dir::new();
    let session = Session::start_with_socket(HostRef::LocalSocket, dir.0.clone(), Arc::new(|| {}), dir.0.join("missing.sock"));
    wait_for(&session, "not running", |view| matches!(view.machine.conn, Conn::NotRunning { .. }));
    let words = lock(&session.view).machine.conn.words(Instant::now());
    assert!(words.starts_with("Not answering"), "{words}");
    session.stop(Duration::from_secs(5));
    // A socket this account may not open names its group and says a new login is needed.
    let denied = host_client::Error::new(4, "socket_denied", "No permission to connect to /run/ark-server-hub/control.sock (socket group arkhub (GID 990)). Group changes take effect at your next login.");
    match classify(&denied) {
        Failure::Final(Conn::NoPermission(why)) => assert!(why.contains("socket group arkhub") && why.contains("next login"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert!(Conn::NoPermission("x".into()).reason(Instant::now(), None).is_some());
}

#[test]
fn a_value_typed_while_its_save_was_on_the_way_stays_a_draft() {
    let mut view = loaded_view();
    view.set_draft("one", "identity_and_network", "session_name", json!("Sent"));
    view.set_draft("one", "identity_and_network", "port", json!(7790));
    let sent = json!({"revisions": {"identity_and_network": {"baseRevision": "r1",
        "fields": {"session_name": {"base": "Base", "value": "Sent"}, "port": {"base": 7777, "value": 7790}}}}});
    // Typed again after the body was built.
    view.set_draft("one", "identity_and_network", "session_name", json!("Typed later"));
    drop_sent_drafts(&mut view, "one", &sent);
    let left: Vec<(&str, &Value)> = view.drafts.iter().map(|d| (d.field.as_str(), &d.value)).collect();
    assert_eq!(left, [("session_name", &json!("Typed later"))]);
}

#[test]
fn a_refusal_of_one_request_leaves_the_connection_as_it_was() {
    let gone = host_client::Error::new(4, "player_not_found", "No such player online");
    assert_eq!(classify_request(&gone), Failure::Answered("No such player online".into()));
    let mut machine = Machine::default();
    machine.answered(Instant::now());
    machine.failed(classify_request(&gone), Instant::now());
    assert!(machine.conn.is_live());
    // A wrong key still ends it, for every request.
    let key = host_client::Error::new(4, "unauthorized", "Wrong operator key");
    assert!(matches!(classify_request(&key), Failure::Final(Conn::Denied(_))));
    // A socket that answered part way may have taken the request: its outcome is unknown, never "refused".
    let cut = host_client::Error::new(1, "remote_connection", "The socket closed before sending a complete reply");
    assert!(matches!(classify_request(&cut), Failure::NoAnswer(_)));
}

#[test]
fn keep_mine_moves_the_whole_group_to_the_hosts_revision() {
    let mut view = loaded_view();
    view.set_draft("one", "identity_and_network", "session_name", json!("Mine"));
    view.set_draft("one", "identity_and_network", "port", json!(7790));
    let conflict = json!({"groups": [{"group": "identity_and_network", "currentRevision": "r2",
        "fields": [{"field": "session_name", "current": "Theirs"}]}]});
    mark_conflicts(&mut view, "one", &conflict);
    view.keep_mine("one", "session_name");
    assert!(view.drafts.iter().all(|d| d.base_revision == "r2" && d.conflict.is_none()));
}

#[test]
fn deleting_or_replacing_a_secret_value_never_sends_it_as_a_conflict_base() {
    let base = "[ServerSettings]\nTarget=https://discord.com/api/webhooks/example/key\n";
    let removed = crate::ini::remove_key(base, "ServerSettings", "Target").0;
    let replaced = crate::ini::set(base, "ServerSettings", "Target", "plain");
    assert!(ini_key_edits(base, &removed).is_none());
    assert!(ini_key_edits(base, &replaced).is_none());
}

#[test]
fn an_ini_edit_is_sent_key_by_key_when_it_can_be_and_whole_otherwise() {
    let base = "[ServerSettings]\nA=1\nB=2\n";
    let edits = ini_key_edits(base, "[ServerSettings]\nA=5\nB=2\nC=3\n").expect("plain keys");
    assert_eq!(
        edits,
        [
            IniKeyEdit {
                section: "ServerSettings".into(),
                key: "A".into(),
                value: Some("5".into()),
                base: Some("1".into())
            },
            IniKeyEdit {
                section: "ServerSettings".into(),
                key: "C".into(),
                value: Some("3".into()),
                base: None
            },
        ]
    );
    let removed = ini_key_edits(base, "[ServerSettings]\nB=2\n").expect("a removed key");
    assert_eq!((removed[0].key.as_str(), removed[0].value.as_deref()), ("A", None));
    // A comment, or a hidden password, can't be told key by key, so the whole text goes.
    assert_eq!(ini_key_edits(base, "; mine\n[ServerSettings]\nA=1\nB=2\n"), None);
    assert_eq!(ini_key_edits(base, "[ServerSettings]\nA=1\nB=2\nServerAdminPassword=x\n"), None);
    let draft = Draft {
        host_id: "h".into(),
        profile_id: "one".into(),
        group: INI_GROUP.into(),
        field: "GameUserSettings.ini".into(),
        base_revision: "r1".into(),
        base: json!(base),
        value: json!("; mine\n[ServerSettings]\nA=1\nB=2\n"),
        conflict: None,
    };
    assert_eq!(
        ini_edit_body(&draft),
        json!({"file": "GameUserSettings.ini", "baseRevision": "r1", "content": "; mine\n[ServerSettings]\nA=1\nB=2\n"})
    );
    let mut redacted = Draft {
        base: json!("[ServerSettings]\r\nServerAdminPassword=\r\nServerPassword=\r\nXPMultiplier=1"),
        value: json!("[ServerSettings]\nServerAdminPassword=\nServerPassword=\nXPMultiplier=2"),
        ..draft
    };
    assert!(kept_on_disk(&redacted));
    redacted.value = json!("ServerAdminPassword=private");
    assert!(!kept_on_disk(&redacted));
    std::mem::swap(&mut redacted.value, &mut redacted.base);
    assert!(!kept_on_disk(&redacted));
}

#[test]
fn a_successful_ini_save_keeps_the_settings_failure_from_the_same_click() {
    let dir = Dir::new();
    let stub = stub(move |line, _| match line {
        "GET /api/host/capabilities" => {
            let mut caps = caps();
            caps["operations"]["iniEdit"] = json!(1);
            Some((200, caps))
        }
        "GET /api/host/1/profiles" => Some((200, profiles())),
        "GET /api/host/1/profiles/one?include=settings" => Some((
            200,
            json!({"profile":{"id":"one","settings":{"schedule":{"auto_update":false}},"revisions":{"schedule":"s1"}}}),
        )),
        "POST /api/host/1/profiles/one/edit" => Some((400, json!({"error":"invalid_request","message":"Schedule rejected"}))),
        "POST /api/host/1/profiles/one/ini" => Some((202, json!({"hostId":"stub-host","jobId":"job-2"}))),
        _ => None,
    });
    let session = session(&stub, &dir);
    wait_for(&session, "settings", |view| view.settings.contains_key("one"));
    {
        let mut view = lock(&session.view);
        assert!(view.set_draft("one", "schedule", "auto_update", json!(true)));
        assert!(view.set_ini_draft("one", "Game.ini", "r1", "[Game]\nA=1\n", "[Game]\nA=2\n"));
        session.send(view.save_command("one", None));
    }
    wait_for(&session, "INI saved", |view| view.ini_draft("one", "Game.ini").is_none());
    assert_eq!(
        lock(&session.view).saves.get("one"),
        Some(&SaveState::NotSaved("Schedule rejected".into()))
    );
    assert!(session.stop(Duration::from_secs(5)));
}

#[test]
fn a_save_goes_past_the_hosts_lock_only_for_the_server_unlocked_here() {
    let dir = Dir::new();
    // As Beta 5 answers: the override is known on an edit, and refused as unknown on the end of an upload.
    let stub = stub(move |line, body| match line {
        "GET /api/host/capabilities" => {
            let mut caps = caps();
            caps["operations"]["iniEdit"] = json!(1);
            caps["operations"]["transfers"] = json!(1);
            Some((200, caps))
        }
        "GET /api/host/1/profiles" => Some((200, profiles())),
        "POST /api/host/1/profiles/one/ini" if body["force"] == true => Some((202, json!({"hostId":"stub-host","jobId":"job-2"}))),
        "POST /api/host/1/profiles/one/ini" => Some((
            409,
            json!({"error":"operation_refused","message":crate::settings_file::RUNNING_LOCK}),
        )),
        "POST /api/host/1/transfers" => Some((202, json!({"hostId": "stub-host", "transfer": {"id": "tx", "nextOffset": 0}}))),
        "POST /api/host/1/transfers/tx/chunk" => {
            let next = body["offset"].as_u64().unwrap() + INI_TRANSFER_CHUNK_BYTES as u64;
            Some((
                200,
                json!({"hostId": "stub-host", "transfer": {"id": "tx", "nextOffset": next.min(80_000)}}),
            ))
        }
        "POST /api/host/1/transfers/tx/finalize" if body["force"] == true => Some((
            400,
            json!({"error":"unknown_field","message":"Request contains unknown fields","fields":["force"]}),
        )),
        _ => None,
    });
    let session = session(&stub, &dir);
    wait_for(&session, "live", |view| view.machine.conn.is_live());
    let save = |unlocked: Option<&str>| {
        let mut view = lock(&session.view);
        view.unlocked = unlocked.map(str::to_owned);
        view.saves.remove("one");
        session.send(view.save_command("one", None));
    };
    assert!(lock(&session.view).set_ini_draft("one", "Game.ini", "r1", "[Game]\nA=1\n", "[Game]\nA=2\n"));
    // Another server being unlocked says nothing about this one.
    for unlocked in [None, Some("two")] {
        save(unlocked);
        wait_for(&session, "refused", |view| {
            view.saves.get("one") == Some(&SaveState::NotSaved(LOCKED_THERE.into()))
        });
    }
    assert!(!LOCKED_THERE.contains("force"));
    assert!(stub
        .seen("POST /api/host/1/profiles/one/ini")
        .iter()
        .all(|body| body.get("force").is_none()));
    assert!(lock(&session.view).ini_draft("one", "Game.ini").is_some());
    save(Some("one"));
    wait_for(&session, "saved", |view| view.saves.get("one") == Some(&SaveState::Saved));
    assert!(lock(&session.view).drafts.is_empty(), "the draft it carried is done with");
    assert_eq!(stub.seen("POST /api/host/1/profiles/one/ini").len(), 3);
    // One large enough to be uploaded.
    let large = format!("; mine\n{}", "x".repeat(80_000 - 7));
    assert!(lock(&session.view).set_ini_draft("one", "Game.ini", "r1", "", &large));
    save(Some("one"));
    wait_for(
        &session,
        "an old host's answer",
        |view| matches!(view.saves.get("one"), Some(SaveState::NotSaved(why)) if why.contains("update that Hub") && !why.contains("fields")),
    );
    assert_eq!(stub.seen("POST /api/host/1/transfers/tx/finalize")[0]["force"], true);
    assert!(session.stop(Duration::from_secs(5)));
}

#[test]
fn an_ini_save_conflict_keeps_the_edit_shows_theirs_and_keep_mine_puts_it_on_their_text() {
    let dir = Dir::new();
    let edits = Arc::new(AtomicUsize::new(0));
    let counted = edits.clone();
    let stub = stub(move |line, _| match line {
        "GET /api/host/capabilities" => {
            let mut caps = caps();
            caps["operations"]["iniEdit"] = json!(1);
            caps["operations"]["iniRead"] = json!(1);
            Some((200, caps))
        }
        "GET /api/host/1/profiles" => Some((200, profiles())),
        "GET /api/host/1/profiles/one/ini" => Some((200, json!({"files": {}}))),
        "POST /api/host/1/profiles/one/ini" if counted.fetch_add(1, Ordering::SeqCst) == 0 => Some((
            409,
            json!({"error": "revision_conflict", "message": "GameUserSettings.ini changed since editing began", "groups": [],
                "iniFiles": [{"file": {"profileId": "one", "name": "GameUserSettings.ini"}, "baseRevision": "r1",
                    "currentRevision": "r2", "content": "[ServerSettings]\nA=1\nB=9\n",
                    "lastChange": {"operator": "key:abc", "atMs": 5},
                    "conflicts": [{"section": "ServerSettings", "key": "A", "current": "1"}]}]}),
        )),
        "POST /api/host/1/profiles/one/ini" => Some((202, json!({"hostId": "stub-host", "jobId": "job-2"}))),
        _ => None,
    });
    let session = session(&stub, &dir);
    wait_for(&session, "live", |view| view.machine.conn.is_live());
    assert!(lock(&session.view).set_ini_draft(
        "one",
        "GameUserSettings.ini",
        "r1",
        "[ServerSettings]\nA=0\nB=2\n",
        "[ServerSettings]\nA=5\nB=2\n"
    ));
    session.send(lock(&session.view).save_command("one", None));
    wait_for(&session, "conflict", |view| {
        matches!(view.saves.get("one"), Some(SaveState::NotSaved(_)))
    });
    {
        let view = lock(&session.view);
        let draft = view.ini_draft("one", "GameUserSettings.ini").expect("kept");
        assert_eq!(draft.value, json!("[ServerSettings]\nA=5\nB=2\n"));
        let theirs = draft.conflict.as_ref().expect("marked");
        assert_eq!((theirs.by.as_str(), theirs.revision.as_str()), ("key:abc", "r2"));
    }
    // A marked file is not sent until the person chooses.
    session.send(lock(&session.view).save_command("one", Some("GameUserSettings.ini")));
    session.send(Command::Retry);
    wait_for(&session, "poll", |_| stub.seen("GET /api/host/1/profiles").len() >= 3);
    assert_eq!(edits.load(Ordering::SeqCst), 1);
    // Keep mine puts this window's change on their text, keeping their B.
    lock(&session.view).keep_mine_ini("one", "GameUserSettings.ini");
    assert_eq!(
        lock(&session.view).ini_draft("one", "GameUserSettings.ini").unwrap().value,
        json!("[ServerSettings]\nA=5\nB=9\n")
    );
    session.send(lock(&session.view).save_command("one", None));
    wait_for(&session, "saved", |view| view.saves.get("one") == Some(&SaveState::Saved));
    let sent = stub.seen("POST /api/host/1/profiles/one/ini");
    assert_eq!(sent[1]["baseRevision"], "r2");
    assert_eq!(
        sent[1]["edits"],
        json!([{"section": "ServerSettings", "key": "A", "value": "5", "base": "1"}])
    );
    assert!(lock(&session.view).drafts.is_empty());
    wait_for(&session, "read again", |view| view.reads.contains_key("ini:one"));
    assert!(session.stop(Duration::from_secs(5)));
}

#[test]
fn a_new_alert_link_is_drafted_in_memory_only() {
    let dir = Dir::new();
    let link = Draft {
        host_id: "stub-host".into(),
        profile_id: APP_SETTINGS.into(),
        group: "app".into(),
        field: "hooks".into(),
        base_revision: "a1".into(),
        base: json!([]),
        value: json!([{"name": "Ops", "url": "https://discord.example/api/webhooks/1/token-in-the-link"}]),
        conflict: None,
    };
    let plain = Draft {
        field: "stop_minutes".into(),
        base: json!(15),
        value: json!(5),
        ..link.clone()
    };
    store_drafts(&dir.0, "stub-host", &[link, plain.clone()]).unwrap();
    let text = std::fs::read_to_string(dir.0.join(DRAFTS_FILE)).unwrap();
    assert!(!text.contains("token-in-the-link"), "{text}");
    assert_eq!(load_drafts(&dir.0, "stub-host"), vec![plain]);
}

#[test]
fn hosts_storing_drafts_at_once_keep_each_others() {
    let dir = Dir::new();
    let hosts: Vec<String> = (0..8).map(|n| format!("host-{n}")).collect();
    std::thread::scope(|scope| {
        for host in &hosts {
            let dir = &dir.0;
            scope.spawn(move || {
                let draft = Draft {
                    host_id: host.clone(),
                    profile_id: "one".into(),
                    group: "identity_and_network".into(),
                    field: "session_name".into(),
                    base_revision: "r1".into(),
                    base: json!("Base"),
                    value: json!(host),
                    conflict: None,
                };
                for _ in 0..25 {
                    store_drafts(dir, host, std::slice::from_ref(&draft)).unwrap();
                }
            });
        }
    });
    for host in &hosts {
        assert_eq!(load_drafts(&dir.0, host).len(), 1, "{host}'s draft was dropped");
    }
}

#[test]
fn a_checks_fix_is_not_sent_to_a_host_gone_stale() {
    let stub = host(|_, _| Some((202, json!({"result": "fixed"}))));
    let dir = Dir::new();
    let session = session(&stub, &dir);
    wait_for(&session, "a live host", |view| view.machine.conn.is_live());
    lock(&session.view).machine.conn = Conn::Stale { since: Instant::now() };
    session.send(Command::Preview {
        key: "fix:1".into(),
        operation: "applyCheckFix",
        path: "/api/host/1/profiles/one/checks/steamcmd/fix".into(),
        body: json!({"requestId": "fix-request"}),
    });
    wait_for(&session, "the fix's answer", |view| view.reads.contains_key("fix:1"));
    let answer = lock(&session.view).reads["fix:1"].result.clone();
    assert_eq!(answer, Err("Not sent: the host isn't live.".to_owned()));
    assert!(!stub.seen.lock().unwrap().iter().any(|(line, _)| line.contains("/fix")));
    session.send(Command::Stop);
}

#[test]
fn drop_sent_drafts_preserves_unrelated_null_draft() {
    let mut view = View::default();
    view.drafts.push(Draft {
        host_id: "stub-host".into(),
        profile_id: "one".into(),
        group: "identity_and_network".into(),
        field: "session_name".into(),
        base_revision: "r1".into(),
        base: json!("Old"),
        value: json!("New"),
        conflict: None,
    });
    view.drafts.push(Draft {
        host_id: "stub-host".into(),
        profile_id: "one".into(),
        group: "passwords".into(),
        field: "server_password".into(),
        base_revision: "p1".into(),
        base: Value::Null,
        value: Value::Null,
        conflict: None,
    });
    let sent = json!({
        "revisions": {
            "identity_and_network": {
                "baseRevision": "r1",
                "fields": {
                    "session_name": {"base": "Old", "value": "New"}
                }
            }
        }
    });
    drop_sent_drafts(&mut view, "one", &sent);
    assert_eq!(view.drafts.len(), 1);
    assert_eq!(view.drafts[0].field, "server_password");
    assert_eq!(view.drafts[0].value, Value::Null);
}

#[test]
fn a_revoked_key_during_an_app_settings_read_ends_the_connection() {
    let mut c = caps();
    c["operations"]["appSettings"] = json!(1);
    let stub = stub(move |line, _| match line {
        "GET /api/host/capabilities" => Some((200, c.clone())),
        "GET /api/host/1/profiles" => Some((200, profiles())),
        "GET /api/host/1/settings" => Some((401, json!({"error":"unauthorized","message":"Revoked key"}))),
        _ => None,
    });
    let dir = Dir::new();
    let session = session(&stub, &dir);
    wait_for(&session, "live", |view| view.machine.conn.is_live());
    session.send(Command::Load(APP_SETTINGS.into()));
    wait_for(&session, "denied on settings read", |view| {
        matches!(view.machine.conn, Conn::Denied(_)) && view.app_load_error.is_some()
    });
    assert!(session.stop(Duration::from_secs(5)));
}

#[test]
fn preview_fatal_auth_error_transitions_connection_state() {
    let mut c = caps();
    c["operations"]["killPreview"] = json!(1);
    let stub = stub(move |line, _| match line {
        "GET /api/host/capabilities" => Some((200, c.clone())),
        "GET /api/host/1/profiles" => Some((200, profiles())),
        "POST /api/host/1/profiles/one/kill/preview" => Some((401, json!({"error": "unauthorized", "message": "Revoked key"}))),
        _ => None,
    });
    let dir = Dir::new();
    let session = session(&stub, &dir);
    wait_for(&session, "live", |view| view.machine.conn.is_live());
    session.send(Command::Preview {
        key: "kill:1".into(),
        operation: "killPreview",
        path: "/api/host/1/profiles/one/kill/preview".into(),
        body: json!({}),
    });
    wait_for(&session, "denied after preview 401", |view| {
        matches!(view.machine.conn, Conn::Denied(_))
    });
    assert!(session.stop(Duration::from_secs(5)));
}

#[test]
fn a_settled_restore_keeps_only_its_plan_id_after_scrubbing_the_body() {
    let stub = stub(|line, _| match line {
        "GET /api/host/1/profiles" => Some((200, profiles())),
        "GET /api/host/capabilities" => {
            let mut result = caps();
            result["operations"]["backupRestore"] = json!(1);
            Some((200, result))
        }
        "POST /api/host/1/profiles/one/backups/restore/execute" => Some((202, json!({"hostId":"stub-host","jobId":"job-1"}))),
        _ => None,
    });
    let dir = Dir::new();
    let session = session(&stub, &dir);
    wait_for(&session, "live", |view| view.machine.conn.is_live());
    session.send(Command::Call(Call {
        profile: Some("one".into()),
        label: "Restore survivor".into(),
        operation: "backupRestore",
        path: "/api/host/1/profiles/one/backups/restore/execute".into(),
        body: json!({"planId":"reviewed-plan"}),
    }));
    wait_for(&session, "accepted restore", |view| {
        view.commands
            .first()
            .is_some_and(|c| matches!(&c.outcome, Outcome::Accepted { job: Some(job) } if job == "job-1"))
    });
    {
        let view = lock(&session.view);
        assert_eq!(view.commands[0].body, Value::Null);
        assert_eq!(view.commands[0].plan_id(), Some("reviewed-plan"));
    }
    assert!(session.stop(Duration::from_secs(5)));
}

#[test]
fn settled_commands_scrub_request_body_from_memory() {
    let stub = host(|line, _| {
        if line == "POST /api/host/1/profiles/one/edit" {
            Some((202, json!({"jobId": "job-1", "changedFields": ["server_password"]})))
        } else {
            None
        }
    });
    let dir = Dir::new();
    let session = session(&stub, &dir);
    wait_for(&session, "live", |view| view.machine.conn.is_live());
    lock(&session.view).drafts.push(Draft {
        host_id: "stub-host".into(),
        profile_id: "one".into(),
        group: "passwords".into(),
        field: "server_password".into(),
        base_revision: "p1".into(),
        base: Value::Null,
        value: json!("super-secret-value"),
        conflict: None,
    });
    session.send(lock(&session.view).save_command("one", None));
    wait_for(&session, "saved", |view| {
        view.commands
            .iter()
            .any(|c| c.operation == "profileEdit" && matches!(c.outcome, Outcome::Accepted { .. }))
    });
    let view = lock(&session.view);
    let record = view.commands.iter().find(|c| c.operation == "profileEdit").unwrap();
    assert_eq!(record.body, Value::Null);
    drop(view);
    assert!(session.stop(Duration::from_secs(5)));
}

#[test]
fn a_missing_or_mismatched_roster_or_log_is_not_an_empty_list() {
    for (key, op, field) in [("players:one", "players", "players"), ("log:one", "logs", "lines")] {
        assert!(checked_page_read(key, op, json!({})).is_err());
        assert!(checked_page_read(key, op, json!({"profileId": "two", (field): []})).is_err());
        assert!(checked_page_read(key, op, json!({"profileId": "one", (field): [null]})).is_err());
        assert!(checked_page_read(key, op, json!({"profileId": "one", (field): []})).is_ok());
        assert!(checked_page_read(key, op, json!({(field): []})).is_ok());
    }
}

#[test]
fn passive_reads_do_not_reset_quiet_or_wake_when_unchanged() {
    let mut c = caps();
    c["operations"]["players"] = json!(1);
    let stub = stub(move |line, _| match line {
        "GET /api/host/capabilities" => Some((200, c.clone())),
        "GET /api/host/1/profiles" => Some((200, profiles())),
        "GET /api/host/1/profiles/one/players" => Some((200, json!({"players": []}))),
        _ => None,
    });
    let dir = Dir::new();
    let frames = Arc::new(AtomicUsize::new(0));
    let count = frames.clone();
    let session = Session::start(
        saved(&stub.address),
        dir.0.clone(),
        Arc::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
        }),
    );
    session.send(Command::Trust(stub.pin.clone()));
    wait_for(&session, "live", |view| view.machine.conn.is_live());
    // Let the initial poll's wake settle before measuring passive read wakes.
    std::thread::sleep(Duration::from_millis(50));
    lock(&session.view).machine.quiet = QUIET_POLLS;
    let before_first = frames.load(Ordering::SeqCst);
    // First read populates the cache and wakes once, without resetting quiet.
    session.send(Command::Read {
        key: "players:one".into(),
        operation: "players",
        path: "/api/host/1/profiles/one/players".into(),
    });
    wait_for(&session, "first read", |view| {
        view.reads.get("players:one").is_some_and(|f| f.result.is_ok()) && frames.load(Ordering::SeqCst) > before_first
    });
    assert_eq!(lock(&session.view).machine.quiet, QUIET_POLLS);
    let first_at = lock(&session.view).reads["players:one"].at;
    let after_first = frames.load(Ordering::SeqCst);
    // Second identical read must neither reset quiet nor request another frame.
    session.send(Command::Read {
        key: "players:one".into(),
        operation: "players",
        path: "/api/host/1/profiles/one/players".into(),
    });
    wait_for(&session, "second read finished", |view| {
        view.reads.get("players:one").is_some_and(|f| f.at > first_at)
    });
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(lock(&session.view).machine.quiet, QUIET_POLLS);
    assert_eq!(frames.load(Ordering::SeqCst), after_first);
    assert!(session.stop(Duration::from_secs(5)));
}

#[test]
fn log_search_matches_response_passes_checked_page_read() {
    assert!(checked_page_read(
        "log:one",
        "logs",
        json!({"profileId": "one", "matches": [{"offset": 0, "line": "Server started"}]})
    )
    .is_ok());
    assert!(checked_page_read("log:one", "logs", json!({"profileId": "one", "matches": []})).is_ok());
    assert!(checked_page_read(
        "log:one",
        "logs",
        json!({"profileId": "two", "matches": [{"offset": 0, "line": "wrong"}]})
    )
    .is_err());
    assert!(checked_page_read("log:one", "logs", json!({"profileId": "one", "matches": [{"line": "no offset"}]})).is_err());
}

#[test]
fn persistent_profile_load_failure_still_backs_off_quiet_counter() {
    let stub = stub(move |line, _| match line {
        "GET /api/host/capabilities" => Some((200, caps())),
        "GET /api/host/1/profiles" => Some((
            200,
            json!({"profiles": [{"id": "one", "name": "Island", "map": "TheIsland_WP", "state": "stopped", "playersOnline": 0, "revisions": {"schedule": "s1"}}]}),
        )),
        "GET /api/host/1/profiles/one?include=settings" => Some((500, json!({"error": "internal", "message": "disk busy"}))),
        _ => None,
    });
    let dir = Dir::new();
    let session = session(&stub, &dir);
    wait_for(&session, "first profile error", |view| view.profile_load_errors.contains_key("one"));
    // Subsequent identical failing polls must increment `quiet` rather than pinning it at 0.
    session.send(Command::Retry);
    wait_for(&session, "quiet backoff", |view| view.machine.quiet >= 1);
    assert!(
        stub.seen("GET /api/host/1/profiles/one?include=settings").len() >= 2,
        "expected at least two profile load attempts"
    );
    assert!(session.stop(Duration::from_secs(5)));
}

#[test]
fn large_whole_file_ini_edit_uses_chunked_transfer_fallback() {
    let dir = Dir::new();
    let received_chunks = Arc::new(std::sync::Mutex::new(Vec::<(u64, String)>::new()));
    let chunks_ref = received_chunks.clone();
    let stub = stub(move |line, body| match line {
        "GET /api/host/capabilities" => {
            let mut c = caps();
            c["operations"]["iniEdit"] = json!(1);
            c["operations"]["iniRead"] = json!(1);
            c["operations"]["transfers"] = json!(1);
            Some((200, c))
        }
        "GET /api/host/1/profiles" => Some((200, profiles())),
        "GET /api/host/1/profiles/one/ini" => Some((200, json!({"files": {}}))),
        "POST /api/host/1/transfers" => Some((202, json!({"hostId": "stub-host", "transfer": {"id": "tx-ini-1", "nextOffset": 0}}))),
        "POST /api/host/1/transfers/tx-ini-1/chunk" => {
            let offset = body["offset"].as_u64().unwrap();
            let data = body["data"].as_str().unwrap().to_owned();
            // Compute decoded byte count from base64 length and padding.
            let pad = data.bytes().rev().take_while(|&b| b == b'=').count();
            let decoded_len = (data.len() / 4) * 3 - pad;
            chunks_ref.lock().unwrap().push((offset, data));
            Some((
                200,
                json!({"hostId": "stub-host", "transfer": {"id": "tx-ini-1", "nextOffset": offset + decoded_len as u64}}),
            ))
        }
        "POST /api/host/1/transfers/tx-ini-1/finalize" => Some((202, json!({"hostId": "stub-host", "jobId": "job-tx-ini"}))),
        _ => None,
    });
    let session = session(&stub, &dir);
    wait_for(&session, "live", |view| view.machine.conn.is_live());
    // Construct a > 64 KiB whole-file INI edit with comment changes so ini_key_edits returns None.
    let large_text = format!("; header\n[ServerSettings]\n{}", "A=1\n".repeat(18_000));
    assert!(large_text.len() > 64 * 1024);
    assert!(lock(&session.view).set_ini_draft("one", "Game.ini", "r1", "; old\n[ServerSettings]\nA=0\n", &large_text));
    session.send(lock(&session.view).save_command("one", None));
    wait_for(&session, "saved via transfer", |view| {
        view.saves.get("one") == Some(&SaveState::Saved)
    });
    assert!(
        stub.seen("POST /api/host/1/profiles/one/ini").is_empty(),
        "large INI edit must use transfers rather than exceeding inline iniEdit request limit"
    );
    let starts = stub.seen("POST /api/host/1/transfers");
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0]["purpose"], "ini_game");
    assert_eq!(starts[0]["length"], large_text.len());
    assert_eq!(starts[0]["baseRevision"], "r1");
    assert!(received_chunks.lock().unwrap().len() >= 2, "expected multiple 32 KiB chunks");
    let ends = stub.seen("POST /api/host/1/transfers/tx-ini-1/finalize");
    assert!(ends.len() == 1 && ends[0].get("force").is_none());
    assert!(lock(&session.view).drafts.is_empty());
    assert!(session.stop(Duration::from_secs(5)));
}
