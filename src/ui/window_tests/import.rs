//! Adding a server that is already there: how each step looks, on this PC and on a host.
use super::wizard::Wizard;
use super::*;
use crate::config::Server;
use crate::engine::lock;
use crate::remote_host::{Command, Fetched};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

const DINO_BAY: &str = "[SessionSettings]\nSessionName=Dino Bay\n[ServerSettings]\nServerAdminPassword=made-up\nServerPassword=made-up\nRCONEnabled=True\nRCONPort=27020\n[/Script/Engine.GameSession]\nMaxPlayers=40\n";

/// An install with these worlds, each of so many MB.
fn install(folder: &Path, ini: &str, worlds: &[(&str, &str, usize)]) {
    let server = Server {
        folder: folder.to_string_lossy().into_owned(),
        ..Server::default()
    };
    fs::create_dir_all(server.win64()).unwrap();
    fs::write(server.server_exe(), "").unwrap();
    fs::create_dir_all(server.ini_dir()).unwrap();
    fs::write(server.ini_dir().join("GameUserSettings.ini"), ini).unwrap();
    for (at, (inside, map, size)) in worlds.iter().enumerate() {
        let dir = folder.join("ShooterGame").join("Saved").join("SavedArks").join(inside);
        fs::create_dir_all(&dir).unwrap();
        let world = dir.join(format!("{map}.ark"));
        fs::write(&world, vec![0; size * 1024 * 1024]).unwrap();
        // Each was played some days before the last.
        let played = std::time::SystemTime::now() - Duration::from_secs(at as u64 * 250_000);
        fs::File::options().write(true).open(&world).unwrap().set_modified(played).unwrap();
    }
}

/// A window whose first frame is already kept, as that one brings the fonts.
fn pictured() -> Window {
    let mut w = Window::new();
    w.painter = Some(Default::default());
    w
}

/// The setup for a server on this PC with `folder` typed in.
fn typed(folder: &Path) -> Window {
    let mut w = pictured();
    w.app.engine.config().servers_folder = "D:/ASA Servers".into();
    w.app.wizard = Some(Wizard::existing());
    w.frames(4);
    let at = w.boxes()[0].rect.center();
    w.click(at);
    w.frame(vec![Event::Text(folder.to_string_lossy().into_owned())]);
    w.frames(3);
    w
}

/// Lets the setup finish reading its folder, which can take a while on a busy PC.
fn read_through(w: &mut Window) {
    let began = Instant::now();
    w.settle();
    while w.app.wizard.as_ref().is_some_and(Wizard::is_reading) {
        assert!(began.elapsed() < Duration::from_secs(60), "the folder is still being read");
        w.settle();
    }
    w.frames(3);
}

/// The same once it is read.
fn read(folder: &Path) -> Window {
    let mut w = typed(folder);
    w.press("Continue");
    read_through(&mut w);
    w
}

fn has_keyboard(w: &Window, name: &str) -> bool {
    let held = w.ctx.memory(|m| m.focused()).and_then(|id| w.ctx.read_response(id));
    held.is_some_and(|held| w.nodes.iter().any(|n| n.name == name && n.rect == held.rect))
}

/// The keyboard alone goes from the folder to the server, and Back keeps what was typed.
#[test]
fn an_install_is_added_with_the_keyboard_alone() {
    let root = own_dir("import-keys");
    let folder = root.join("Dino Bay");
    install(&folder, DINO_BAY, &[("Ragnarok_WP", "Ragnarok_WP", 1)]);
    let mut w = read(&folder);
    assert!(w.find("Review your server").is_some());
    assert!(w.find("Map, Ragnarok, found from its world").is_some());
    w.app.engine.use_test_settings_target(&root.join("state").join("config.json"));
    w.app.engine.config().no_save = false;
    let before = w.app.engine.config().servers.len();
    w.key(Key::Escape, Modifiers::NONE);
    w.frames(3);
    assert!(w.find("Server folder").is_some());
    assert_eq!(w.boxes()[0].value, folder.to_string_lossy(), "going back keeps the folder");
    w.press("Continue");
    read_through(&mut w);
    assert_eq!(w.app.engine.config().servers.len(), before, "nothing is added before the last step");
    // The step hands the keyboard to its button.
    assert!(has_keyboard(&w, "Add server"));
    w.key(Key::Enter, Modifiers::NONE);
    w.settle();
    let names: Vec<_> = w.nodes.iter().map(|n| n.name.as_str()).collect();
    assert!(w.app.wizard.is_none(), "{names:?}");
    let config = w.app.engine.config();
    let server = config.servers.last().unwrap();
    assert_eq!(
        (server.name.as_str(), server.map.as_str(), server.max_players),
        ("Dino Bay", "Ragnarok_WP", 40)
    );
}

/// The keyboard is on the way forward in a new server's setup too, as Enter on Not now would throw away what was typed.
#[test]
fn enter_never_closes_the_setup_of_a_new_server() {
    let mut w = Window::new();
    w.app.wizard = Some(Wizard::default());
    w.frames(4);
    w.press("Use a server already on this PC");
    w.frames(3);
    w.frame(vec![Event::Text("D:/made-up".into())]);
    assert_eq!(w.boxes()[0].value, "D:/made-up", "the folder box has the keyboard");
    w.key(Key::Enter, Modifiers::NONE);
    w.frames(3);
    assert!(w.app.wizard.is_some());

    let mut w = Window::new();
    w.app.wizard = Some(Wizard::default());
    w.frames(4);
    w.press("Create a new server");
    w.frames(3);
    assert!(has_keyboard(&w, "Continue"));
    w.click(w.boxes()[0].rect.center());
    w.frame(vec![Event::Text(" two".into())]);
    w.press("Continue");
    w.frames(3);
    assert!(w.find("Step 2 of 3").is_some());
    w.press("Back");
    w.frames(3);
    assert!(has_keyboard(&w, "Continue") && w.boxes()[0].value.contains(" two"));
    w.key(Key::Enter, Modifiers::NONE);
    w.frames(3);
    assert!(w.find("Step 2 of 3").is_some());
}

/// The setup's own button. The page behind it has one of the same name, further up.
fn add_server(w: &Window) -> Rect {
    let all = w.nodes.iter().filter(|n| n.name == "Add server" && n.rect.is_positive());
    all.map(|n| n.rect).max_by(|a, b| a.top().total_cmp(&b.top())).expect("the button")
}

/// Enter as it is while held: pressed once, then repeating.
fn hold_enter(w: &mut Window, repeat: bool, pressed: bool) {
    w.frame(vec![Event::Key {
        key: Key::Enter,
        physical_key: None,
        pressed,
        repeat,
        modifiers: Modifiers::NONE,
    }]);
}

/// Enter held on Continue in the folder step must not race through the review as well. A folder on a fast drive is
/// read before the next frame.
fn hold_enter_on_the_folder(w: &mut Window, root: &Path) {
    w.app.engine.use_test_settings_target(&root.join("state").join("config.json"));
    w.app.engine.config().no_save = false;
    let before = w.app.engine.config().servers.len();
    for _ in 0..10 {
        if has_keyboard(w, "Continue") {
            break;
        }
        w.key(Key::Tab, Modifiers::NONE);
        w.frames(2);
    }
    assert!(has_keyboard(w, "Continue"));
    hold_enter(w, false, true);
    for _ in 0..40 {
        hold_enter(w, true, true);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(w.find("Review your server").is_some(), "it stays on the review");
    assert_eq!(w.app.engine.config().servers.len(), before);
    hold_enter(w, false, false);
    w.frames(3);
}

#[test]
fn a_held_enter_stops_at_the_review() {
    let root = own_dir("import-held");
    let folder = root.join("Dino Bay");
    install(&folder, DINO_BAY, &[("Ragnarok_WP", "Ragnarok_WP", 1)]);
    let mut w = typed(&folder);
    hold_enter_on_the_folder(&mut w, &root);
    assert!(has_keyboard(&w, "Add server"), "let go of, Enter means the next step again");

    let mut w = pictured();
    w.app.engine.config().servers_folder = root.join("Servers").to_string_lossy().into_owned();
    w.app.wizard = Some(Wizard::default());
    w.frames(4);
    w.press("Create a new server");
    w.press("Continue");
    w.frames(3);
    hold_enter_on_the_folder(&mut w, &root);
    assert!(has_keyboard(&w, "Create and install"));
}

/// An install beside the settings of a manager that keeps its backups elsewhere.
fn managed(root: &Path) -> PathBuf {
    let folder = root.join("Managed/Bay");
    install(&folder, DINO_BAY, &[("TheIsland_WP", "TheIsland_WP", 2)]);
    let backups = root.join("Kept").to_string_lossy().replace('\\', "/");
    fs::write(
        root.join("Managed/Settings.config"),
        format!(
            r#"{{"ServerMap":"TheIsland_WP","ClusterID":"bay","OverrideDefaultBackupsLocation":true,"AltSaveDirectoryName":"{backups}"}}"#
        ),
    )
    .unwrap();
    folder
}

#[test]
fn the_backup_question_is_in_view_when_it_is_asked() {
    let root = own_dir("import-trust");
    let mut w = read(&managed(&root));
    w.size = Vec2::new(860.0, 620.0);
    w.frames(4);
    const TICK: &str = "I trust this backup location";
    let in_view = |w: &Window| {
        let above = w.named("Step 2 of 2").rect.bottom();
        let below = add_server(w).top();
        w.nodes
            .iter()
            .any(|n| n.name == TICK && n.rect.top() >= above && n.rect.bottom() <= below)
    };
    assert!(!in_view(&w), "it starts below what is shown");
    w.click(add_server(&w).center());
    w.frames(12);
    assert!(w.nodes.iter().any(|n| n.name.starts_with("Check the backup location")));
    assert!(in_view(&w));
    assert!(has_keyboard(&w, TICK));
}

/// Its install waits for another server's, and the page it lands on says so.
#[test]
fn a_new_server_whose_install_waits_says_so_on_its_overview() {
    let root = own_dir("new-waits");
    let steam = root.join("steamcmd.exe");
    fs::write(&steam, "").unwrap();
    let mut w = Window::new();
    w.app.engine.use_test_settings_target(&root.join("state").join("config.json"));
    {
        let mut config = w.app.engine.config();
        config.no_save = false;
        config.servers_folder = root.join("Servers").to_string_lossy().into_owned();
        config.steamcmd_path = steam.to_string_lossy().into_owned();
    }
    w.app.engine.live()[0].state = State::Installing;
    let before = w.app.engine.config().servers.len();
    w.app.wizard = Some(Wizard::default());
    w.frames(4);
    w.press("Create a new server");
    w.press("Continue");
    w.press("Continue");
    read_through(&mut w);
    w.press("Create and install");
    read_through(&mut w);
    let names: Vec<_> = w.nodes.iter().map(|n| n.name.as_str()).collect();
    assert!(w.app.wizard.is_none(), "{names:?}");
    assert_eq!(w.app.engine.config().servers.len(), before + 1);
    assert!(w.app.view == View::Server(before));
    assert_eq!(w.app.engine.waiting_for(before), Some("update"));
    assert!(w.find("Queued").is_some(), "{names:?}");
    let cancel = "Cancel queued work for My ARK Server";
    w.press(cancel);
    assert_eq!(w.app.engine.waiting_for(before), None);
    assert!(w.find("Install server").is_some(), "it can still be installed later");
}

#[test]
fn import_pictures() {
    let root = own_dir("import-looks");
    let one = root.join("Dino Bay");
    install(&one, DINO_BAY, &[("Ragnarok_WP", "Ragnarok_WP", 4)]);
    let two = root.join("Two worlds");
    install(
        &two,
        DINO_BAY,
        &[("Ragnarok_WP", "Ragnarok_WP", 4), ("TheIsland_WP", "TheIsland_WP", 2)],
    );
    let none = root.join("No world");
    install(&none, "", &[]);
    let custom = root.join("Mod map");
    install(&custom, DINO_BAY, &[("Svartalfheim", "Svartalfheim_WP", 3)]);
    let managed = managed(&root);
    let elsewhere = root.join("Other folder");
    install(
        &elsewhere,
        DINO_BAY,
        &[
            ("../MyWorld/Ragnarok_WP", "Ragnarok_WP", 4),
            ("../My World/TheIsland_WP", "TheIsland_WP", 2),
        ],
    );

    let mut w = pictured();
    w.app.wizard = Some(Wizard::default());
    w.looks("import-start", |_| {});
    typed(&one).looks("import-folder", |_| {});
    read(&one).looks("import-review", |_| {});
    let mut w = read(&two);
    w.looks("import-two-worlds", |_| {});
    let open_list = |w: &mut Window| {
        // It can still be open from the look before.
        if !w.nodes.iter().any(|n| n.name.contains(", played ")) {
            let list = w.nodes.iter().find(|n| n.role == Role::ComboBox).expect("the map list");
            w.click(list.rect.center());
        }
    };
    w.looks("import-two-worlds-list", open_list);
    let choose = |w: &mut Window, world: &str| {
        open_list(w);
        let at = w.nodes.iter().find(|n| n.name.starts_with(world)).expect("the world").rect.center();
        w.click(at);
    };
    let mut w = read(&elsewhere);
    w.looks("import-other-save", |_| {});
    choose(&mut w, "Ragnarok in MyWorld");
    w.looks("import-other-save-chosen", |_| {});
    choose(&mut w, "The Island in My World");
    w.click(add_server(&w).center());
    w.looks("import-other-save-unusable", |_| {});
    read(&none).looks("import-no-world", |_| {});
    read(&custom).looks("import-mod-map", |_| {});
    let mut w = read(&managed);
    w.looks("import-manager", |_| {});
    w.looks("import-manager-trust", |w| w.click(add_server(w).center()));
    read(&root.join("Gone")).looks("import-gone", |_| {});
    let mut w = read(&root);
    w.looks("import-several", |_| {});
    let mut w = typed(&one);
    w.app.engine.config().servers[0].folder = one.to_string_lossy().into_owned();
    w.press("Continue");
    read_through(&mut w);
    w.looks("import-taken", |_| {});

    let mut w = pictured();
    w.app.engine.config().servers_folder = root.to_string_lossy().into_owned();
    w.app.engine.config().steamcmd_path = "C:/hub-test-nowhere/steamcmd.exe".into();
    w.app.wizard = Some(Wizard::default());
    w.frames(4);
    w.press("Create a new server");
    w.looks("new-details", |_| {});
    w.press("Continue");
    w.looks("new-folder", |_| {});
    w.press("Continue");
    read_through(&mut w);
    w.looks("new-review", |_| {});
}

#[test]
fn host_import_pictures() {
    let (app, commands) = client::live_host(&["profileImport", "profileImportFound", "folders"], json!({}));
    let mut w = pictured();
    super::theme::apply(&w.ctx);
    w.app = app;
    let ask = |w: &mut Window| {
        w.app.client_open_import(0);
        w.frames(4);
        let at = w.boxes()[0].rect.center();
        w.click(at);
        w.frame(vec![Event::Text("/srv/ark/bay".into())]);
        w.frames(3);
    };
    let go = |w: &mut Window, button: &str, answer: Result<Value, String>| {
        let name = w
            .nodes
            .iter()
            .find(|n| n.name.starts_with(button))
            .expect("the button")
            .name
            .clone();
        w.press(&name);
        w.frames(2);
        let key = commands
            .try_iter()
            .filter_map(|command| match command {
                Command::Preview { key, .. } => Some(key),
                _ => None,
            })
            .last()
            .expect("the host is asked");
        let fetched = Fetched {
            at: Instant::now(),
            result: answer,
        };
        lock(&w.app.client.as_ref().unwrap().session.view).reads.insert(key, fetched);
        w.frames(3);
    };
    let plan = |found: Value| {
        Ok(json!({"plan": {"id": "p", "targets": {
            "profiles": [{"name": "Dino Bay", "folder": "/srv/ark/bay", "map": "TheIsland_WP"}],
            "found": found,
        }}}))
    };
    ask(&mut w);
    w.looks("import-host-folder", |_| {});
    let worlds = json!([
        {"map": "Ragnarok_WP", "bytes": 431_000_000, "saved": 1_766_300_000, "folder": "Ragnarok_WP"},
        {"map": "TheIsland_WP", "bytes": 88_000_000, "saved": 1_750_000_000, "folder": "TheIsland_WP"},
    ]);
    let facts = json!({"sessionName": "Dino Bay", "players": 40, "playersFound": true, "joinPassword": true, "adminPassword": true,
        "port": 7777, "portFound": true, "rconPort": 27020, "rconPortFound": true, "rcon": true, "mods": 12, "worlds": worlds});
    go(&mut w, "Preview on", plan(json!({"facts": facts, "notes": [], "installs": []})));
    assert!(has_keyboard(&w, "Map"));
    w.looks("import-host-review", |_| {});
    w.press("Back");
    w.frames(3);
    let installs = json!([
        {"name": "Bay", "folder": "/srv/ark/bay/Bay", "taken": true},
        {"name": "Ragnarok", "folder": "/srv/ark/bay/Ragnarok", "taken": false},
    ]);
    go(&mut w, "Preview on", plan(json!({"facts": {}, "notes": [], "installs": installs})));
    assert!(has_keyboard(&w, "Continue"));
    w.looks("import-host-several", |_| {});
    w.press("Back");
    w.frames(3);
    let why = "The server's settings couldn't be read, so nothing was added. GameUserSettings.ini may be in use or damaged.";
    go(&mut w, "Preview on", Err(why.into()));
    assert!(has_keyboard(&w, "Try again"));
    w.looks("import-host-error", |_| {});
}
