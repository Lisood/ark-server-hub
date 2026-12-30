//! A lost world and a lost player, from the first sign of it to a finished restore, with backups the Hub made itself.
use super::restore::{cluster, seen, until_shown, ID};
use super::*;
use crate::backup::Contents;
use chrono::Local;
use std::sync::Arc;
use std::time::{Duration, Instant};

const USUAL: Vec2 = Vec2::new(1280.0, 800.0);
/// Everything of the longest page is on screen, so each button can be pressed.
const TALL: Vec2 = Vec2::new(1280.0, 2600.0);
const OTHER: &str = "111e11a3b2c4d5e6f708192a3b4c5d6e";
const WORLD: &str = "TheIsland_WP.ark";

/// Bytes that don't pack, as a real save hardly does.
fn world(size: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x.to_le_bytes()
    };
    (0..size.div_ceil(8)).flat_map(|_| next()).take(size).collect()
}

/// A backup the Hub makes of what is there now, dated `hours` ago.
fn back_up(server: &crate::config::Server, hours: i64, manual: bool, build: Option<&str>) {
    let what = Contents {
        map: server.map.clone(),
        advanced: true,
        profiles: true,
        cluster: None,
        settings: vec![],
        mods: vec![],
        save_games: None,
        server: None,
        before_update: build.map(str::to_owned),
    };
    let made =
        crate::backup::create_made_owned(&server.saves_dir(), &server.backups_dir(), manual, &what, false, &server.endpoint).unwrap();
    let at = Local::now() - chrono::TimeDelta::hours(hours);
    let end = if manual { "_Manual.zip" } else { ".zip" };
    let name = format!("{}_{}{end}", server.map, at.format("%d.%m.%Y_%H.%M.%S"));
    std::fs::rename(&made.path, made.path.with_file_name(name)).unwrap();
}

fn until(w: &mut Window, what: &str, mut done: impl FnMut(&mut Window) -> bool) {
    let end = Instant::now() + Duration::from_secs(60);
    while !done(w) {
        assert!(Instant::now() < end, "{what} never came: {:?}", shown(w));
        w.frame(Vec::new());
        std::thread::sleep(Duration::from_millis(10));
    }
    w.frames(3);
}

fn shown(w: &Window) -> Vec<&str> {
    w.nodes.iter().map(|n| n.name.as_str()).filter(|n| !n.is_empty()).collect()
}

fn says(w: &Window, words: &str) -> bool {
    w.nodes.iter().any(|n| n.name.contains(words))
}

fn fits(w: &mut Window, look: &str) {
    for node in w.nodes.iter().filter(|n| n.focusable && n.rect.is_positive()) {
        assert!(node.rect.right() <= w.size.x + 0.5, "{look}: {:?} is cut off", node.name);
    }
}

fn clear_backups(server: &crate::config::Server) {
    for old in std::fs::read_dir(server.backups_dir()).unwrap().flatten() {
        if old.path().extension().is_some_and(|x| x == "zip") {
            std::fs::remove_file(old.path()).unwrap();
        }
    }
}

/// The Island with five backups of a grown world, one from before an update, and then a world a tenth of its size.
fn lost(name: &str) -> (Window, crate::paths::OwnDir, Vec<u8>) {
    let (w, root) = cluster(name);
    let server = w.app.engine.config().servers[0].clone();
    clear_backups(&server);
    std::fs::create_dir_all(server.win64()).unwrap();
    std::fs::write(server.server_exe(), "").unwrap();
    let live = server.saves_dir().join(WORLD);
    let grown = world(3 << 20, 7);
    std::fs::write(&live, &grown).unwrap();
    back_up(&server, 30, false, None);
    back_up(&server, 26, false, Some("18273645"));
    back_up(&server, 20, true, None);
    back_up(&server, 10, false, None);
    back_up(&server, 6, false, None);
    std::fs::write(&live, world(300 << 10, 9)).unwrap();
    (w, root, grown)
}

/// Has the timer's backup find the loss.
fn find_loss(w: &mut Window) {
    w.app.engine.backup_now(0, false);
    until(w, "the loss", |w| w.app.engine.world_lost("island").is_some());
    until(w, "the end of the backup", |w| !w.app.engine.live()[0].backing_up);
    w.app.engine.refresh_check_issues();
}

#[test]
fn a_lost_world_is_brought_back_from_the_notice() {
    let (mut w, _root, grown) = lost("lost-world");
    let engine = w.app.engine.clone();
    let server = engine.config().servers[0].clone();
    find_loss(&mut w);
    w.app.view = View::Home;
    w.settle();
    w.press("Notifications");
    w.settle_at(USUAL, 1.0);
    w.picture("lost-1-bell");
    let mut buttons = w.nodes.iter().map(|n| n.name.clone());
    let open = buttons.find(|n| n.starts_with("Open") && n.contains("ackups")).unwrap();
    w.press(&open);
    w.settle();
    assert!(w.app.page == Page::Backups && w.app.tab == 0);
    w.app.set_notices_open(false);
    w.looks_checked("lost-2-list", fits);
    w.settle_at(USUAL, 1.0);
    let marks: Vec<Pos2> = w
        .nodes
        .iter()
        .filter(|n| n.name.starts_with("Kept"))
        .map(|n| n.rect.center())
        .collect();
    w.frame(vec![Event::PointerMoved(marks[1])]);
    w.frames(15);
    w.picture("lost-2-list-hover");

    let mut restore: Vec<Pos2> = w
        .nodes
        .iter()
        .filter(|n| n.role == Role::Button && n.name == "Restore")
        .map(|n| n.rect.center())
        .collect();
    restore.sort_by(|a, b| a.y.total_cmp(&b.y));
    w.click(restore[1]);
    w.settle();
    w.looks_checked("lost-3-restore", |_, _| {});
    w.settle_at(USUAL, 1.0);
    w.press("Restore everything");
    w.frames(2);
    w.picture("lost-4-restoring");
    until(&mut w, "the restore", |w| !w.app.engine.restore_running(Some("island")));
    w.settle_at(USUAL, 1.0);
    w.picture("lost-5-restored");
    assert!(std::fs::read(server.saves_dir().join(WORLD)).unwrap() == grown);
    assert!(engine.world_lost("island").is_none());
    engine.refresh_check_issues();
    w.press("Notifications");
    w.settle();
    w.picture("lost-6-bell-after");
    assert!(!says(&w, "Keep the new world"), "nothing is left to decide");
    w.app.set_notices_open(false);
    w.settle();
    w.press("Undo last restore");
    w.settle();
    w.looks_checked("lost-7-undo", |_, _| {});
}

#[test]
fn a_new_world_is_kept_only_after_its_owner_was_asked() {
    let (mut w, _root, _) = lost("lost-keep");
    let engine = w.app.engine.clone();
    find_loss(&mut w);
    w.settle();
    w.press("Notifications");
    w.settle();
    w.press("Keep the new world for The Island PvE");
    std::thread::sleep(Duration::from_millis(500));
    w.settle_at(USUAL, 1.0);
    assert!(
        engine.world_lost("island").is_some(),
        "one click must not give up the older backups"
    );
    w.looks_checked("lost-keep-asked", |w, look| {
        assert!(says(w, "Keep the new world only if you started it over"), "{look}");
    });
    w.settle_at(USUAL, 1.0);
    w.press("Cancel");
    w.app.set_notices_open(true);
    w.settle();
    w.press("Keep the new world for The Island PvE");
    w.settle();
    w.press("Keep the new world");
    until(&mut w, "the answer", |w| w.app.engine.world_lost("island").is_none());
    engine.refresh_check_issues();
    w.app.set_notices_open(true);
    w.settle();
    assert!(w.find("Keep the new world for The Island PvE").is_none());
}

#[test]
fn a_wipe_says_how_it_went() {
    let (mut w, _root, _) = lost("wipe-here");
    let engine = w.app.engine.clone();
    let there = engine.config().servers[0].saves_dir();
    w.app.dialog = Some(Dialog::Wipe(0));
    w.settle_at(USUAL, 1.0);
    w.picture("wipe-1-asked");
    // A world no backup can be made of.
    let held = std::fs::read(there.join(WORLD)).unwrap();
    std::fs::remove_file(there.join(WORLD)).unwrap();
    std::fs::write(there.join(format!("{ID}.arkprofile")), b"someone").unwrap();
    w.press("Wipe world");
    until(&mut w, "the refused wipe", |w| {
        w.app.engine.live()[0].state == State::Stopped && says(w, "Start the server once so it makes a world")
    });
    w.settle_at(USUAL, 1.0);
    w.picture("wipe-2-refused");
    std::fs::write(there.join(WORLD), held).unwrap();
    // A backup folder that can't be used.
    let good = engine.config().servers[0].backup_dir.clone();
    let blocked = there.join("blocked.txt");
    std::fs::write(&blocked, b"a file").unwrap();
    engine.config().servers[0].backup_dir = blocked.to_string_lossy().into_owned();
    w.app.dialog = Some(Dialog::Wipe(0));
    w.settle();
    w.press("Wipe world");
    until(&mut w, "the failed backup", |w| {
        w.app.engine.live()[0].state == State::Stopped && says(w, "nothing was wiped. The server's console says why")
    });
    w.settle_at(USUAL, 1.0);
    w.picture("wipe-3-no-backup");
    engine.config().servers[0].backup_dir = good;
    std::fs::remove_file(&blocked).unwrap();
    w.app.dialog = Some(Dialog::Wipe(0));
    w.settle();
    w.press("Wipe world");
    until(&mut w, "the wipe", |w| {
        !there.join(WORLD).exists() && w.app.engine.live()[0].state == State::Stopped
    });
    w.app.open_page(Page::Backups);
    w.settle_at(USUAL, 1.0);
    w.picture("wipe-4-done");
    assert!(engine.world_lost("island").is_none());
}

/// Real sizes and every kind of file the game keeps beside a world, packed by the Hub's own backup.
#[test]
fn a_lost_player_of_a_full_server_comes_back_alone_and_goes_again_with_undo() {
    let (mut w, _root, _) = lost("real-player");
    let engine = w.app.engine.clone();
    let server = engine.config().servers[0].clone();
    let there = server.saves_dir();
    clear_backups(&server);
    let mine = there.join(format!("{ID}.arkprofile"));
    let good = world(48 << 10, 21);
    std::fs::write(&mine, &good).unwrap();
    for (name, size) in [
        (format!("{ID}.profilebak"), 48),
        (format!("{OTHER}.arkprofile"), 52),
        ("1184023377.arktribe".into(), 20),
        ("1184023377.tribebak".into(), 20),
        ("TheIsland_WP_AntiCorruptionBackup.bak".into(), 300),
    ] {
        std::fs::write(there.join(name), world(size << 10, size as u64)).unwrap();
    }
    back_up(&server, 28, false, None);
    back_up(&server, 5, false, None);
    // A new character was made since.
    let fresh = world(9 << 10, 31);
    std::fs::write(&mine, &fresh).unwrap();
    {
        let now = Local::now().format("%Y-%m-%d %H:%M").to_string();
        let mut config = engine.config();
        config.servers[0].history = Arc::new(vec![
            seen("Bobbie", "Rex", ID, &now),
            seen("Bobbie", "Raptor Queen", OTHER, "2026-12-20 21:30"),
        ]);
        config.servers[1].history = Arc::new(Vec::new());
    }
    let state = || {
        let files = std::fs::read_dir(&there).unwrap().flatten().map(|e| e.path());
        let mut all: Vec<_> = files
            .filter(|path| path.is_file() && *path != mine)
            .map(|path| (path.clone(), std::fs::read(path).unwrap()))
            .collect();
        all.sort();
        all
    };
    let others = state();
    w.app.open_find_player();
    w.settle();
    w.frame(vec![Event::Text("bobbie".into())]);
    w.settle();
    w.looks_checked("player-1-two-matches", fits);
    w.settle_at(USUAL, 1.0);
    // The wrong one first.
    w.press("Check and restore Bobbie (Raptor Queen)");
    w.settle();
    assert!(says(&w, "Raptor Queen") && says(&w, OTHER));
    w.press("Check now");
    until_shown(&mut w, "Result");
    w.settle();
    w.picture("player-2-wrong-one");
    w.settle_at(TALL, 1.0);
    w.press("Back to Find a player");
    w.settle_at(USUAL, 1.0);
    w.press("Check and restore Bobbie (Rex)");
    w.settle();
    assert!(
        w.app.tab == 6 && says(&w, ID) && !says(&w, OTHER) && w.find("Result").is_none(),
        "nothing of the other player is left: {:?}",
        shown(&w)
    );
    // They are playing.
    engine.live()[0].state = State::Running;
    engine.live()[0].players = vec![crate::logwatch::Player {
        name: "Bobbie".into(),
        id: ID.into(),
        profile: String::new(),
    }];
    w.press("Check now");
    until_shown(&mut w, "Result");
    w.settle();
    w.settle_at(USUAL, 1.0);
    w.picture("player-3-online");
    w.settle_at(TALL, 1.0);
    w.picture("player-3-online-whole");
    engine.live()[0].state = State::Stopped;
    engine.live()[0].players.clear();
    w.settle_at(TALL, 1.0);
    w.press("Check again");
    until(&mut w, "a clear result", |w| w.find("Ready to restore").is_some());
    w.settle();
    let mut tests: Vec<&Node> = w.nodes.iter().filter(|n| n.name.starts_with("Test backup from")).collect();
    assert_eq!(tests.len(), 2, "both backups have them");
    tests.sort_by(|a, b| a.rect.top().total_cmp(&b.rect.top()));
    let newest = tests[0].name.clone();
    w.press(&newest);
    until_shown(&mut w, "Tested, OK");
    w.settle_at(TALL, 1.0);
    w.picture("player-4-review");
    // The game wrote the file since.
    std::fs::write(&mine, world(9 << 10, 32)).unwrap();
    w.press("I checked the player, the server and the backup time");
    w.press("Restore this player");
    until(&mut w, "the refusal", |w| says(w, "nothing was restored"));
    w.settle_at(USUAL, 1.0);
    w.picture("player-5-failed");
    w.settle_at(TALL, 1.0);
    std::fs::write(&mine, &fresh).unwrap();
    w.press("Check now");
    until(&mut w, "a clear result", |w| w.find("Ready to restore").is_some());
    w.settle();
    w.press(&newest);
    until_shown(&mut w, "Tested, OK");
    w.settle_at(TALL, 1.0);
    w.press("I checked the player, the server and the backup time");
    w.press("Restore this player");
    w.frames(2);
    w.picture("player-6-restoring");
    w.settle_at(USUAL, 1.0);
    until(&mut w, "the check after the restore", |w| w.find("Result").is_some());
    w.settle();
    w.picture("player-7-restored");
    let done = w.nodes.iter().find(|n| n.name.contains("You can undo this under Backups")).unwrap();
    let above = w.named("Back to Find a player").rect.bottom();
    assert!(
        above > 180.0 && done.rect.top() > above && done.rect.bottom() < USUAL.y,
        "how it went stays in sight: {:?}",
        done.rect
    );
    assert!(
        std::fs::read(&mine).unwrap() == good && state() == others,
        "only that one file changed"
    );
    w.app.open_page(Page::Backups);
    w.settle_at(USUAL, 1.0);
    w.picture("player-8-backups");
    // They played since.
    let played = world(50 << 10, 33);
    std::fs::write(&mine, &played).unwrap();
    w.press("Undo last restore");
    w.settle();
    w.picture("player-9-undo");
    w.press("Undo restore");
    w.frames(2);
    until(&mut w, "the refused undo", |w| !w.app.engine.restore_running(Some("island")));
    w.settle_at(USUAL, 1.0);
    w.picture("player-9-undo-refused");
    assert!(std::fs::read(&mine).unwrap() == played, "what they played since is not thrown away");
    std::fs::write(&mine, &good).unwrap();
    w.press("Undo last restore");
    w.settle();
    w.press("Undo restore");
    until(&mut w, "the undo", |_| std::fs::read(&mine).unwrap() == fresh);
    w.settle_at(USUAL, 1.0);
    w.picture("player-9-undone");
    assert!(state() == others);
}

#[test]
fn a_waiting_file_leaves_room_for_its_button() {
    let (mut w, _root) = cluster("waiting-file");
    w.app.engine.config().servers[0].pending_files = vec![["GameUserSettings.ini".into(), "[ServerSettings]\nA=1\n".into()]];
    w.app.backups.pending_open = Some(0);
    w.looks_checked("waiting-file", |w, look| {
        let line = w.nodes.iter().find(|n| n.name.starts_with("the whole file")).unwrap().rect;
        let button = w.named("Remove").rect;
        assert!(line.right() <= button.left(), "{look}: {line:?} {button:?}");
    });
}

/// Its saves are on another drive, which is away.
#[cfg(windows)]
#[test]
fn the_page_warns_when_the_link_to_the_backups_leads_nowhere() {
    let (mut w, root) = cluster("page-broken-link");
    let server = w.app.engine.config().servers[0].clone();
    let saved = server.game_dir().join("Saved");
    let other = root.join("other-drive");
    std::fs::rename(&saved, &other).unwrap();
    assert!(crate::paths::junction(&saved, &other));
    assert!(server.backups_dir().is_dir());
    std::fs::rename(&other, root.join("away")).unwrap();
    w.app.open_page(Page::Backups);
    w.looks_checked("backups-link-away", |w, look| {
        until(w, "the warning", |w| {
            says(w, "Could not read all world backups. Check the backup folder.")
        });
        fits(w, look);
    });
}
