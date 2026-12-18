use super::tests::{saved_json, settings_in};
use super::*;
use crate::secure::linux_secret_fixture;
use serde_json::{json, Value};

const BARE_FIELDS: [&str; 8] = [
    "/curseforge_key",
    "/discord_token",
    "/eos_client_secret",
    "/web_password",
    "/hooks/0/url",
    "/rcon_profiles/0/password",
    "/api_keys/0/key",
    "/servers/0/webhook_url",
];
const TAGGED_FIELDS: [&str; 2] = ["/servers/0/rcon_password", "/servers/0/server_password"];

fn blank_settings() -> Value {
    json!({
        "hooks": [{"url": ""}], "rcon_profiles": [{"password": ""}], "api_keys": [{"key": ""}],
        "servers": [{"name": "Fixture", "endpoint": "fixture", "webhook_url": "", "rcon_password": "", "server_password": ""}],
        "curseforge_key": "", "discord_token": "", "eos_client_secret": "", "web_password": "",
    })
}

fn field_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap()
}

fn tagged(field: &str) -> Value {
    json!({"linux_v1": linux_secret_fixture(field)})
}

fn assert_fields(saved: &Value, fixture: &Value, fields: &[&str]) {
    for field in fields {
        assert_eq!(
            serde_json::to_vec(saved.pointer(field).unwrap()).unwrap(),
            serde_json::to_vec(fixture.pointer(field).unwrap()).unwrap(),
            "{field}",
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn secret_envelope_linux_config_round_trips_and_keeps_unreadable_values() {
    use crate::state_dirs::{sealing_key, SEALING_KEY};

    let (dir, path) = settings_in("linux-config-sealing");
    crate::secure::TEST_KEY_DIR.set(Some(dir.clone()));
    let key_path = dir.join(SEALING_KEY);
    let mut config = Config {
        discord_token: "fixture-discord".into(),
        web_password: "fixture-web".into(),
        api_keys: vec![ApiKey {
            key: "fixture-api".into(),
            ..Default::default()
        }],
        servers: vec![Server {
            name: "Island".into(),
            endpoint: "island".into(),
            rcon_password: "fixture-admin".into(),
            webhook_url: "https://example.invalid/fixture-webhook".into(),
            pending_files: vec![["Game.ini".into(), "[Fixture]\nSecret=fixture-whole".into()]],
            pending_ini: vec![[
                "GameUserSettings.ini".into(),
                "ServerSettings".into(),
                "SpectatorPassword".into(),
                "fixture-edit".into(),
            ]],
            ..Default::default()
        }],
        ..Default::default()
    };
    assert!(!key_path.exists());
    config.save_at(&path, MAX_SETTINGS).unwrap().require_persisted().unwrap();
    assert!(key_path.exists());
    assert!(!fs::read_to_string(&path).unwrap().contains("fixture-"));
    let original = saved_json(&path);
    let fields = [
        "/discord_token",
        "/web_password",
        "/api_keys/0/key",
        "/servers/0/rcon_password",
        "/servers/0/webhook_url",
        "/servers/0/pending_files/0",
        "/servers/0/pending_ini/0",
    ];
    let key = sealing_key(&dir, false).unwrap();
    assert_eq!(
        key.open("host", "discord_token", original["discord_token"].as_str().unwrap())
            .unwrap(),
        config.discord_token
    );
    assert_eq!(
        key.open_tagged("island", "pending_files", &original["servers"][0]["pending_files"][0][1])
            .unwrap(),
        config.servers[0].pending_files[0][1]
    );
    let reopened = Config::read(&path);
    assert_eq!(reopened.secret_values(), config.secret_values());
    assert_eq!(reopened.servers[0].pending_files, config.servers[0].pending_files);
    assert_eq!(reopened.servers[0].pending_ini, config.servers[0].pending_ini);
    assert!(reopened.load_problem.is_none());

    let mut wrong_endpoint = original.clone();
    wrong_endpoint["servers"][0]["endpoint"] = json!("another");
    fs::write(&path, serde_json::to_vec(&wrong_endpoint).unwrap()).unwrap();
    let moved = Config::read(&path);
    assert_eq!(moved.discord_token, config.discord_token);
    assert!(moved.servers[0].rcon_password.is_empty());
    assert!(moved.servers[0].webhook_url.is_empty());
    assert!(moved.servers[0].pending_files.is_empty() && moved.servers[0].pending_ini.is_empty());
    assert!(moved.servers[0].start_hold().is_some());
    moved.save_at(&path, MAX_SETTINGS).unwrap().require_persisted().unwrap();
    assert_fields(&saved_json(&path), &original, &fields[3..]);
    fs::write(&path, serde_json::to_vec(&original).unwrap()).unwrap();

    let original_key = fs::read(&key_path).unwrap();
    fs::remove_file(&key_path).unwrap();
    for has_wrong_key in [false, true] {
        if has_wrong_key {
            // A key is never made silently over values sealed with a lost one.
            let refused = sealing_key(&dir, true).err().unwrap().to_string();
            assert!(
                refused.contains("secrets import-key") && refused.contains("secrets new-key"),
                "{refused}"
            );
            assert!(!key_path.exists());
            let (_, lost) = crate::state_dirs::replace_lost_sealing_key(&dir).unwrap();
            assert!(lost.is_some());
        }
        let before = fs::read(&key_path).ok();
        let unreadable = Config::read(&path);
        assert!(unreadable.secret_values().is_empty());
        assert!(unreadable.has_unreadable());
        assert!(unreadable
            .load_problem
            .as_deref()
            .is_some_and(|text| text.contains("Discord") && text.contains("waiting edits of Island")));
        assert!(unreadable.servers[0].start_hold().is_some());
        assert!(unreadable.servers[0].pending_files.is_empty() && unreadable.servers[0].pending_ini.is_empty());
        unreadable.save_at(&path, MAX_SETTINGS).unwrap().require_persisted().unwrap();
        assert_fields(&saved_json(&path), &original, &fields);
        assert_eq!(fs::read(&key_path).ok(), before);
    }
    fs::write(&key_path, original_key).unwrap();
    config = Config::read(&path);
    assert_eq!(config.discord_token, "fixture-discord");
    assert_eq!(config.servers[0].pending_files.len(), 1);
    assert!(config.servers[0].start_hold().is_none());
    crate::secure::TEST_KEY_DIR.set(None);
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(windows)]
#[test]
fn secret_envelope_windows_fixtures_remain_compatible() {
    // Both releases use the same DPAPI header and tagged password/queue shape.
    // Simulate another Windows user with an unopenable blob for each settings field.
    for (version, suffix) in [("fixture-a", "13"), ("fixture-b", "ad")] {
        let (dir, path) = settings_in(version);
        let mut fixture = blank_settings();
        let dpapi = |position: usize| format!("{}{suffix}{position:02x}", crate::secure::DPAPI_HEADER);
        for (position, field) in BARE_FIELDS.into_iter().enumerate() {
            *fixture.pointer_mut(field).unwrap() = json!(dpapi(position));
        }
        for (position, field) in TAGGED_FIELDS.into_iter().enumerate() {
            *fixture.pointer_mut(field).unwrap() = json!({"dpapi_v1": dpapi(position + BARE_FIELDS.len())});
        }
        let protect = |text| serde_json::to_value(crate::secure::DpapiV1::protect(text).unwrap()).unwrap();
        fixture["servers"][0]["pending_files"] = json!([["Game.ini", protect("[Fixture]\nKey=1")]]);
        fixture["servers"][0]["pending_ini"] = json!([["Game.ini", "Fixture", "Key", protect("2")]]);
        let raw = serde_json::to_vec(&fixture).unwrap();
        fs::write(&path, &raw).unwrap();
        let mut config = Config::read(&path);
        assert!(config.secret_values().is_empty(), "{version}");
        let before = config.servers[0].take_queued(&["Game.ini"]);
        let note = dir.join("pending.undo");
        let note_plain = serde_json::to_string(&before).unwrap();
        let note_sealed = crate::secure::seal(&note_plain).unwrap();
        fs::write(&note, &note_sealed).unwrap();
        let read_back = QueuedEdits::load(&note).unwrap();
        assert_eq!(serde_json::to_vec(&read_back).unwrap(), note_plain.as_bytes());
        assert_eq!(fs::read(&note).unwrap(), note_sealed.as_bytes());
        assert!(config.servers[0].put_queued_back(read_back));
        assert_eq!(config.save_at(&path, MAX_SETTINGS).unwrap(), SaveOutcome::Persisted);
        let saved = saved_json(&path);
        assert_fields(&saved, &fixture, &BARE_FIELDS);
        assert_fields(&saved, &fixture, &TAGGED_FIELDS);
        let back = Config::read(&path).servers.remove(0).take_queued(&["Game.ini"]);
        assert_eq!(serde_json::to_vec(&back).unwrap(), note_plain.as_bytes());
        let history = copies_in(&dir.join(COPIES_FOLDER));
        for file in [&path.with_extension("bak"), &history[0].0] {
            assert_eq!(fs::read(file).unwrap(), raw, "{version}");
        }
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn secret_envelope_settings_fields_survive_save_spare_and_history() {
    let (dir, path) = settings_in("secret-envelope-settings");
    let mut fixture = blank_settings();
    for field in BARE_FIELDS {
        *fixture.pointer_mut(field).unwrap() = json!(linux_secret_fixture(field_name(field)));
    }
    for field in TAGGED_FIELDS {
        *fixture.pointer_mut(field).unwrap() = tagged(field_name(field));
    }
    fs::write(&path, serde_json::to_vec(&fixture).unwrap()).unwrap();
    let config = Config::read(&path);
    assert!(config.secret_values().is_empty());
    assert!(config.load_problem.is_some());
    assert!(config.servers[0].start_hold().is_some());
    assert_eq!(config.save_at(&path, MAX_SETTINGS).unwrap(), SaveOutcome::Persisted);
    let history = copies_in(&dir.join(COPIES_FOLDER));
    for file in [&path, &path.with_extension("bak"), &history[0].0] {
        let saved = saved_json(file);
        assert_fields(&saved, &fixture, &BARE_FIELDS);
        assert_fields(&saved, &fixture, &TAGGED_FIELDS);
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn secret_envelope_bare_values_in_legacy_slots_survive_save_and_history() {
    let (dir, path) = settings_in("secret-envelope-bare-legacy");
    let mut fixture = blank_settings();
    let server = &mut fixture["servers"][0];
    server["rcon_password"] = json!(linux_secret_fixture("rcon_password"));
    server["server_password"] = json!(linux_secret_fixture("server_password"));
    server["pending_files"] = json!([["Game.ini", linux_secret_fixture("pending_files")]]);
    server["pending_ini"] = json!([[
        "GameUserSettings.ini",
        "ServerSettings",
        "SpectatorPassword",
        linux_secret_fixture("pending_ini")
    ],]);
    let raw = serde_json::to_vec(&fixture).unwrap();
    fs::write(&path, &raw).unwrap();

    let config = Config::read(&path);
    let server = &config.servers[0];
    assert!(server.rcon_password.is_empty() && server.server_password.is_empty());
    assert!(server.pending_files.is_empty() && server.pending_ini.is_empty());
    assert!(server.start_hold().is_some());
    assert_eq!(config.save_at(&path, MAX_SETTINGS).unwrap(), SaveOutcome::Persisted);
    let history = copies_in(&dir.join(COPIES_FOLDER));
    for file in [&path, &path.with_extension("bak"), &history[0].0] {
        let saved = saved_json(file);
        assert_fields(&saved, &fixture, &TAGGED_FIELDS);
        assert_eq!(saved["servers"][0]["pending_files"], fixture["servers"][0]["pending_files"]);
        assert_eq!(saved["servers"][0]["pending_ini"][0], fixture["servers"][0]["pending_ini"][0]);
    }
    assert_eq!(fs::read(dir.join(COPIES_FOLDER).join(version_snapshot("legacy"))).unwrap(), raw);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn secret_envelope_tag_recognition_is_strict() {
    let fixture = tagged("rcon_password");
    assert!(is_sealed(&fixture));
    assert!(!is_sealed(&json!({"dpapi_v1": fixture["linux_v1"]})));
    assert!(!is_sealed(&json!({"linux_v1": fixture["linux_v1"], "extra": true})));
    assert!(!is_sealed(&json!({"linux_v1": "invalid"})));
    assert!(!is_sealed(&json!({"linux_v1": 42})));
}

#[cfg(windows)]
#[test]
fn secret_envelope_waiting_rows_survive_save_history_and_undo_round_trip() {
    let (dir, path) = settings_in("secret-envelope-waiting");
    let mut fixture = blank_settings();
    fixture["servers"][0]["pending_files"] = json!([["Game.ini", tagged("pending_files")]]);
    fixture["servers"][0]["pending_ini"] = json!([
        ["GameUserSettings.ini", "ServerSettings", "SpectatorPassword", tagged("pending_ini")],
        ["Game.ini", "Example", "Visible", "readable"],
    ]);
    fs::write(&path, serde_json::to_vec(&fixture).unwrap()).unwrap();
    let mut config = Config::read(&path);
    assert!(config.servers[0].pending_files.is_empty());
    assert_eq!(config.servers[0].pending_ini.len(), 1);
    assert!(config.servers[0].start_hold().unwrap().contains("SpectatorPassword"));
    assert_eq!(config.save_at(&path, MAX_SETTINGS).unwrap(), SaveOutcome::Persisted);
    let history = copies_in(&dir.join(COPIES_FOLDER));
    let assert_waiting = |saved: Value| {
        let server = &saved["servers"][0];
        for (field, at) in [("pending_files", 1), ("pending_ini", 3)] {
            let expected = &fixture["servers"][0][field][0][at];
            let actual = server[field]
                .as_array()
                .unwrap()
                .iter()
                .find_map(|row| row.get(at).filter(|value| value.get("linux_v1").is_some()));
            assert_eq!(
                actual.map(|value| serde_json::to_vec(value).unwrap()),
                Some(serde_json::to_vec(expected).unwrap()),
                "{field}"
            );
        }
    };
    for file in [&path, &path.with_extension("bak"), &history[0].0] {
        assert_waiting(saved_json(file));
    }
    let note = dir.join("pending.undo");
    let queued = config.servers[0].take_queued(&["Game.ini", "GameUserSettings.ini"]);
    queued.store(&note).unwrap();
    let held = crate::secure::unseal(&fs::read_to_string(&note).unwrap()).unwrap();
    for field in ["pending_files", "pending_ini"] {
        assert!(held.contains(&linux_secret_fixture(field)));
    }
    assert!(config.servers[0].put_queued_back(QueuedEdits::load(&note).unwrap()));
    assert_eq!(config.save_at(&path, MAX_SETTINGS).unwrap(), SaveOutcome::Persisted);
    assert_waiting(saved_json(&path));
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(any(windows, target_os = "linux"))]
#[test]
fn secret_envelope_waiting_order_survives_settings_and_undo() {
    let (dir, path) = settings_in("secret-envelope-order");
    let mut fixture = blank_settings();
    let file = json!(["Game.ini", tagged("pending_files")]);
    let entry = json!(["Game.ini", "Example", "Key", tagged("pending_ini")]);
    fixture["servers"][0]["pending_files"] = json!([file, ["Game.ini", "[Example]\nKey=newer"]]);
    fixture["servers"][0]["pending_ini"] = json!([entry, ["Game.ini", "Example", "Key", "newer"]]);
    fs::write(&path, serde_json::to_vec(&fixture).unwrap()).unwrap();
    let mut config = Config::read(&path);
    let assert_order = || {
        let saved = saved_json(&path);
        for (field, oldest) in [("pending_files", &file), ("pending_ini", &entry)] {
            let rows = saved["servers"][0][field].as_array().unwrap();
            assert_eq!(rows.len(), 2, "{field}");
            assert_eq!(&rows[0], oldest, "{field}");
        }
    };
    assert_eq!(config.save_at(&path, MAX_SETTINGS).unwrap(), SaveOutcome::Persisted);
    assert_order();

    let note = dir.join("pending.undo");
    config.servers[0].take_queued(&["Game.ini"]).store(&note).unwrap();
    let saved = QueuedEdits::load(&note).unwrap();
    assert!(config.servers[0].put_queued_back(saved.clone()));
    assert_eq!(config.save_at(&path, MAX_SETTINGS).unwrap(), SaveOutcome::Persisted);
    assert_order();

    config.servers[0].take_queued(&["Game.ini"]);
    config.servers[0]
        .pending_ini
        .push(["Game.ini".into(), "Example".into(), "Key".into(), "latest".into()]);
    assert!(config.servers[0].put_queued_back(saved.clone()));
    assert_eq!(config.save_at(&path, MAX_SETTINGS).unwrap(), SaveOutcome::Persisted);
    let settings = saved_json(&path);
    let entries = settings["servers"][0]["pending_ini"].as_array().unwrap();
    assert_eq!((entries.len(), &entries[0]), (3, &entry));
    assert_eq!(Config::read(&path).servers[0].pending_ini.last().unwrap()[3], "latest");

    config.servers[0].take_queued(&["Game.ini"]);
    assert!(config.servers[0].queue_file("Game.ini", "[Example]\nKey=latest".into(), true));
    assert!(!config.servers[0].put_queued_back(saved));
    assert_eq!(config.save_at(&path, MAX_SETTINGS).unwrap(), SaveOutcome::Persisted);
    let saved = saved_json(&path);
    assert_eq!(saved["servers"][0]["pending_files"].as_array().unwrap().len(), 1);
    assert_eq!(saved["servers"][0]["pending_ini"], json!([]));
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(any(windows, target_os = "linux"))]
#[test]
fn secret_envelope_undo_restores_password_start_hold() {
    let (dir, path) = settings_in("secret-envelope-undo-hold");
    let mut fixture = blank_settings();
    fixture["servers"][0]["pending_ini"] = json!([["GameUserSettings.ini", "ServerSettings", "SpectatorPassword", tagged("pending_ini")]]);
    fs::write(&path, serde_json::to_vec(&fixture).unwrap()).unwrap();
    let mut config = Config::read(&path);
    let server = &mut config.servers[0];
    assert!(server.start_hold().unwrap().contains("SpectatorPassword"));
    let note = dir.join("pending.undo");
    server.take_queued(&["GameUserSettings.ini"]).store(&note).unwrap();
    // Model a restore that cleared the old hold before the undo note was replayed.
    server.give_up_missing();
    assert!(server.start_hold().is_none());
    let engine = crate::engine::Engine::new(config, false);
    assert!(!engine.start(0, None).unwrap_err().contains("SpectatorPassword"));
    assert!(engine.config().servers[0].put_queued_back(QueuedEdits::load(&note).unwrap()));
    assert!(engine.start(0, None).unwrap_err().contains("SpectatorPassword"));
    engine.config().servers[0].give_up_missing();

    // Older undo notes stored the raw rows without the hold metadata.
    let legacy = json!({"files": [], "ini": [], "foreign": fixture["servers"][0]["pending_ini"]});
    fs::write(&note, serde_json::to_vec(&legacy).unwrap()).unwrap();
    assert!(engine.config().servers[0].put_queued_back(QueuedEdits::load(&note).unwrap()));
    assert!(engine.start(0, None).unwrap_err().contains("SpectatorPassword"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn secret_envelope_waiting_password_can_be_explicitly_replaced_or_given_up() {
    for replace in [true, false] {
        let name = if replace { "replace" } else { "give-up" };
        let (dir, path) = settings_in(name);
        let mut fixture = blank_settings();
        fixture["servers"][0]["pending_files"] = json!([["Game.ini", tagged("pending_files")]]);
        fixture["servers"][0]["pending_ini"] =
            json!([["GameUserSettings.ini", "ServerSettings", "SpectatorPassword", tagged("pending_ini")]]);
        fs::write(&path, serde_json::to_vec(&fixture).unwrap()).unwrap();
        let mut config = Config::read(&path);
        assert!(config.servers[0].start_hold().is_some());
        if replace {
            assert!(config.servers[0].forget_waiting_key("spectatorpassword"));
        } else {
            config.servers[0].give_up_missing();
        }
        assert_eq!(config.save_at(&path, MAX_SETTINGS).unwrap(), SaveOutcome::Persisted);
        assert!(Config::read(&path).servers[0].start_hold().is_none());
        let saved = saved_json(&path);
        assert_eq!(saved["servers"][0]["pending_files"], fixture["servers"][0]["pending_files"]);
        assert_eq!(saved["servers"][0]["pending_ini"], json!([]));
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn secret_envelope_opaque_undo_note_survives_read_clear_and_replace() {
    let (dir, _) = settings_in("secret-envelope-note");
    let path = dir.join("pending.undo");
    let raw = linux_secret_fixture("queued_edits");
    fs::write(&path, &raw).unwrap();
    assert!(QueuedEdits::load(&path).is_err());
    let replacement = QueuedEdits {
        files: vec![["Game.ini".into(), "[Fixture]\nKey=1".into()]],
        ..QueuedEdits::default()
    };
    #[cfg(windows)]
    assert_eq!(
        QueuedEdits::protect_foreign_note(&path).unwrap_err().to_string(),
        format!("the undo note at {} was saved on another system and was kept", path.display())
    );
    assert!(QueuedEdits::default().store(&path).is_err());
    assert_eq!(fs::read(&path).unwrap(), raw.as_bytes());
    assert!(replacement.store(&path).is_err());
    assert_eq!(fs::read(&path).unwrap(), raw.as_bytes());
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(windows)]
#[test]
fn secret_envelope_windows_can_clear_and_replace_an_unreadable_dpapi_note() {
    let (dir, path) = settings_in("foreign-dpapi-note");
    let raw = format!("{}01", crate::secure::DPAPI_HEADER);
    fs::write(&path, &raw).unwrap();
    assert!(QueuedEdits::load(&path).is_err());
    QueuedEdits::default().store(&path).unwrap();
    assert!(!path.exists());

    fs::write(&path, &raw).unwrap();
    let replacement = QueuedEdits {
        files: vec![["Game.ini".into(), "[Fixture]\nKey=1".into()]],
        ..QueuedEdits::default()
    };
    replacement.store(&path).unwrap();
    assert_eq!(QueuedEdits::load(&path).unwrap().files, replacement.files);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn secret_envelope_prefix_alone_is_legacy_plaintext() {
    let (dir, path) = settings_in("legacy-envelope-prefix");
    #[cfg(target_os = "linux")]
    crate::secure::TEST_KEY_DIR.set(Some(dir.clone()));
    let text = "!ark-hub-linux:v1:aes-256-gcm:legacy=value";
    let mut fixture = blank_settings();
    fixture["servers"][0]["server_password"] = json!(text);
    fixture["servers"][0]["pending_ini"] = json!([["Game.ini", "Fixture", "Key", text]]);
    fixture["servers"][0]["pending_files"] = json!([["Game.ini", text]]);
    let raw = serde_json::to_vec(&fixture).unwrap();
    fs::write(&path, &raw).unwrap();

    let settings = Config::read(&path);
    assert!(!settings.has_unreadable());
    let server = &settings.servers[0];
    assert_eq!(server.server_password, text);
    assert_eq!(server.pending_ini[0][3], text);
    assert_eq!(server.pending_files[0][1], text);

    #[cfg(target_os = "linux")]
    crate::state_dirs::sealing_key(&dir, true).unwrap();
    let copy: Value = serde_json::from_slice(&protect_snapshot(raw).unwrap()).unwrap();
    let copy = &copy["servers"][0];
    assert!(is_sealed(&copy["server_password"]));
    assert!(is_sealed(&copy["pending_ini"][0][3]));
    assert!(is_sealed(&copy["pending_files"][0][1]));
    fs::remove_dir_all(dir).unwrap();
    #[cfg(target_os = "linux")]
    crate::secure::TEST_KEY_DIR.set(None);
}

#[cfg(target_os = "linux")]
#[test]
fn secret_envelope_queue_recovery_preserves_an_independent_join_hold() {
    use crate::state_dirs::{sealing_key, SEALING_KEY};

    for damaged in [true, false] {
        let (dir, path) = settings_in(if damaged { "two-join-holds" } else { "queue-join-hold" });
        crate::secure::TEST_KEY_DIR.set(Some(dir.clone()));
        let key_path = dir.join(SEALING_KEY);
        let key = sealing_key(&dir, true).unwrap();
        let parked_key = key_path.with_extension("parked");
        fs::rename(&key_path, &parked_key).unwrap();

        let queued = key.seal_tagged("fixture", "pending_ini", "queued-join").unwrap();
        let mut fixture = blank_settings();
        if damaged {
            fixture["servers"][0]["server_password"] = json!({"damaged": true});
        }
        fixture["servers"][0]["pending_ini"] = json!([["GameUserSettings.ini", "ServerSettings", "ServerPassword", queued]]);
        fs::write(&path, serde_json::to_vec(&fixture).unwrap()).unwrap();
        let config = Config::read(&path);
        assert!(config.servers[0].start_hold().unwrap().contains(JOIN_PASSWORD));
        config.save_at(&path, MAX_SETTINGS).unwrap().require_persisted().unwrap();

        fs::rename(parked_key, key_path).unwrap();
        let mut config = Config::read(&path);
        assert_eq!(config.servers[0].pending_ini[0][3], "queued-join");
        config.servers[0].take_queued_passwords("");
        assert_eq!(config.servers[0].start_hold().is_some(), damaged);
        fs::remove_dir_all(dir).unwrap();
    }
    crate::secure::TEST_KEY_DIR.set(None);
}

#[cfg(target_os = "linux")]
#[test]
fn secret_envelope_duplicate_endpoints_prefer_the_profile_with_kept_values() {
    for field in ["webhook_url", "pending_ini"] {
        let (dir, path) = settings_in(field);
        let mut fixture = blank_settings();
        let mut held = fixture["servers"][0].clone();
        if field == "webhook_url" {
            held[field] = json!(linux_secret_fixture(field));
        } else {
            held[field] = json!([["Game.ini", "Fixture", "Key", tagged(field)]]);
        }
        fixture["servers"].as_array_mut().unwrap().extend([held.clone(), held]);
        fs::write(&path, serde_json::to_vec(&fixture).unwrap()).unwrap();
        let mut config = Config::read(&path);
        assert!(config.fix_endpoints());
        let servers = &config.servers;
        assert_eq!(servers[1].endpoint, "fixture", "{field}");
        assert_ne!(servers[0].endpoint, servers[1].endpoint, "{field}");
        assert_ne!(servers[2].endpoint, servers[1].endpoint, "{field}");
        assert_ne!(servers[0].endpoint, servers[2].endpoint, "{field}");
        fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(target_os = "linux")]
#[test]
fn secret_envelope_profile_copy_reports_missing_values_without_copying_blobs() {
    let (dir, path) = settings_in("profile-copy-kept");
    let mut fixture = blank_settings();
    fixture["servers"][0]["folder"] = json!(dir.join("original"));
    fixture["servers"][0]["server_password"] = tagged("server_password");
    fixture["servers"][0]["webhook_url"] = json!(linux_secret_fixture("webhook_url"));
    fixture["servers"][0]["pending_ini"] = json!([["GameUserSettings.ini", "ServerSettings", "SpectatorPassword", tagged("pending_ini")]]);
    fs::write(&path, serde_json::to_vec(&fixture).unwrap()).unwrap();
    let engine = crate::engine::Engine::new(Config::read(&path), false);
    engine.use_test_settings_target(&path);
    engine
        .copy_server_unless(0, "Copy", dir.join("copy").to_str().unwrap(), false, &Default::default())
        .unwrap();
    let settings = Config::read(&path);
    let copy = &settings.servers[1];
    assert_ne!(copy.endpoint, settings.servers[0].endpoint);
    assert!(copy.server_password.is_empty() && copy.webhook_url.is_empty());
    assert!(copy.kept.is_empty() && copy.foreign_pending.is_empty());
    let hold = copy.start_hold().unwrap();
    assert!(hold.contains(JOIN_PASSWORD) && hold.contains("SpectatorPassword"));
    assert_fields(
        &saved_json(&path),
        &fixture,
        &["/servers/0/server_password", "/servers/0/webhook_url", "/servers/0/pending_ini/0"],
    );
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn secret_envelope_linux_keeps_bare_dpapi_in_password_and_waiting_edit() {
    let (dir, path) = settings_in("bare-dpapi");
    crate::secure::TEST_KEY_DIR.set(Some(dir.clone()));
    let blob = format!("{}01", crate::secure::DPAPI_HEADER);
    let mut fixture = blank_settings();
    fixture["servers"][0]["server_password"] = json!(blob);
    fixture["servers"][0]["pending_ini"] = json!([["GameUserSettings.ini", "ServerSettings", "SpectatorPassword", blob]]);
    fs::write(&path, serde_json::to_vec(&fixture).unwrap()).unwrap();

    let config = Config::read(&path);
    let server = &config.servers[0];
    assert!(server.server_password.is_empty());
    assert!(server.pending_ini.is_empty());
    let hold = server.start_hold().unwrap();
    assert!(hold.contains(JOIN_PASSWORD) && hold.contains("SpectatorPassword"));
    assert!(config.load_problem.is_some());
    config.save_at(&path, MAX_SETTINGS).unwrap().require_persisted().unwrap();
    let current = saved_json(&path);
    assert_fields(&current, &fixture, &["/servers/0/server_password", "/servers/0/pending_ini/0"]);
    assert!(!dir.join(crate::state_dirs::SEALING_KEY).exists());
    fs::remove_dir_all(dir).unwrap();
    crate::secure::TEST_KEY_DIR.set(None);
}

#[cfg(target_os = "linux")]
#[test]
fn secret_envelope_startup_history_does_not_create_a_key() {
    let (dir, path) = settings_in("history-no-key");
    crate::secure::TEST_KEY_DIR.set(Some(dir.clone()));
    let mut fixture = blank_settings();
    fixture["servers"][0]["server_password"] = json!("legacy-join");
    fixture["servers"][0]["webhook_url"] = json!("https://example.invalid/profile");
    fixture["hooks"][0]["url"] = json!("https://example.invalid/global");
    let raw = serde_json::to_vec(&fixture).unwrap();
    fs::write(&path, &raw).unwrap();
    keep_copy(&path, tests::at(1), false).unwrap();
    let history = copies_in(&dir.join(COPIES_FOLDER));
    assert!(!dir.join(crate::state_dirs::SEALING_KEY).exists());
    assert_eq!(fs::read(&history[0].0).unwrap(), raw);
    crate::secure::TEST_KEY_DIR.set(None);
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn secret_envelope_staged_legacy_profile_with_due_wipe_is_rewritten() {
    let (dir, target) = settings_in("staged-legacy-due-wipe");
    crate::secure::TEST_KEY_DIR.set(Some(dir.clone()));
    let mut fixture = blank_settings();
    fixture["servers"][0]["endpoint"] = json!("");
    fixture["servers"][0]["server_password"] = json!("legacy-join");
    fixture["servers"][0]["next_wipe"] = json!("2020-01-01");
    fs::write(target.with_file_name(STAGED_FILE), serde_json::to_vec(&fixture).unwrap()).unwrap();
    fs::write(&target, "{}").unwrap();

    assert_eq!(Config::take_staged(&target, tests::at(1)).as_deref(), Some(EARLIER_BACK));
    let saved = saved_json(&target);
    assert_ne!(saved["servers"][0]["next_wipe"], fixture["servers"][0]["next_wipe"]);
    assert!(is_sealed(&saved["servers"][0]["server_password"]));
    let server = Config::read(&target).servers.remove(0);
    assert!(!server.endpoint.is_empty());
    assert_eq!(server.server_password, "legacy-join");
    crate::secure::TEST_KEY_DIR.set(None);
    fs::remove_dir_all(dir).unwrap();
}
