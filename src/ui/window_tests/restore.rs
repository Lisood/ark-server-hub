//! Finding a player and bringing them back, in the real window: two screens, from any way in.
use super::*;
use crate::config::HistoryEntry;
use crate::engine::lock;
use crate::remote_host::{Command, Conn, Fetched};
use crate::ui::players::investigate::{make_server, ready_report, write_zip};
use serde_json::json;
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(super) const ID: &str = "000e11a3b2c4d5e6f708192a3b4c5d6e";
const BACKUP: &str = "Test backup from Mon 21 Dec 2026, 14:02";
const TICK: &str = "I checked the player, the server and the backup time";
/// The names and numbers of files, which only the folded parts may say.
const TECHNICAL: [&str; 7] = [
    "sha-256",
    "checksum",
    "bytes",
    "optional components",
    "recovery guide",
    ".arkprofile",
    ".zip",
];
const USUAL: Vec2 = Vec2::new(1280.0, 800.0);

pub(super) fn seen(name: &str, survivor: &str, id: &str, last: &str) -> HistoryEntry {
    HistoryEntry {
        name: name.into(),
        profile: survivor.into(),
        id: id.into(),
        first_seen: "2026-12-01 10:00".into(),
        last_seen: last.into(),
        sessions: 4,
    }
}

/// Two stopped maps in one cluster. Bobbie was seen on both, and one backup of The Island has them.
pub(super) fn cluster(name: &str) -> (Window, crate::paths::OwnDir) {
    let root = own_dir(name);
    let mut w = Window::new();
    w.settle_at(USUAL, 1.0);
    let mut servers = vec![
        make_server(&root, "island", "The Island PvE", "TheIsland_WP", "alpha"),
        make_server(&root, "rag", "Ragnarok Cluster", "Ragnarok_WP", "alpha"),
    ];
    for server in &servers {
        std::fs::create_dir_all(server.saves_dir()).unwrap();
    }
    std::fs::create_dir_all(root.join("cluster-shared/clusters/alpha")).unwrap();
    write_zip(
        &servers[0].backups_dir().join("TheIsland_WP_21.12.2026_14.02.00.zip"),
        Some("island"),
        &[("TheIsland_WP.ark", b"world"), (&format!("{ID}.arkprofile"), b"rescued")],
    );
    servers[0].history = Arc::new(vec![
        seen("Bobbie", "Rex", ID, "2026-12-21 14:10"),
        seen("Coral", "Skye", "111e11a3b2c4d5e6f708192a3b4c5d6e", "2026-12-20 21:30"),
        seen("Wanderer", "", "player42", "2026-12-12 08:15"),
    ]);
    servers[1].history = Arc::new(vec![seen("Bobbie", "Rex", ID, "2026-12-20 18:00")]);
    w.app.engine.config().servers = servers;
    for live in w.app.engine.live().iter_mut() {
        live.state = State::Stopped;
    }
    w.app.open_server(0);
    (w, root)
}

/// Draws until something of that name shows, as work on another thread brings it.
pub(super) fn until_shown(w: &mut Window, name: &str) {
    let end = Instant::now() + Duration::from_secs(15);
    while w.find(name).is_none() {
        assert!(
            Instant::now() < end,
            "{name} never came: {:?}",
            w.nodes
                .iter()
                .map(|n| n.name.as_str())
                .filter(|n| !n.is_empty())
                .collect::<Vec<_>>()
        );
        w.frame(Vec::new());
        std::thread::sleep(Duration::from_millis(10));
    }
    w.frames(3);
}

/// Pictures of the whole page, in windows tall enough for it. The last one is left as it is.
fn whole(w: &mut Window, name: &str) {
    for (look, size, text) in [
        ("860-text175", Vec2::new(1505.0, 2800.0), 1.75),
        ("860", Vec2::new(860.0, 1600.0), 1.0),
        ("1280", Vec2::new(1280.0, 1600.0), 1.0),
    ] {
        w.settle_at(size, text);
        w.picture(&format!("{name}-whole-{look}"));
        plain(w, look);
    }
}

fn says(w: &Window, words: &str) -> bool {
    w.nodes.iter().any(|n| n.name.contains(words))
}

/// The page in plain words, and nothing cut off at the right.
fn plain(w: &mut Window, look: &str) {
    for node in w.nodes.iter().filter(|n| n.rect.is_positive()) {
        let name = node.name.to_lowercase();
        for word in ["investigat", "scan", "crc", "candidate", "readiness"].iter().chain(&TECHNICAL) {
            assert!(!name.contains(word), "{look}: {:?}", node.name);
        }
        if node.focusable {
            assert!(node.rect.right() <= w.size.x + 0.5, "{look}: {:?} is cut off", node.name);
        }
    }
}

fn hover(w: &mut Window, at: Pos2) {
    w.frame(vec![Event::PointerMoved(at)]);
    w.frames(15);
}

/// The list to pick from that comes `nth` on the page.
fn picker(w: &Window, nth: usize) -> Pos2 {
    let mut found: Vec<_> = w.nodes.iter().filter(|n| n.role == Role::ComboBox).map(|n| n.rect).collect();
    found.sort_by(|a, b| (a.top(), a.left()).partial_cmp(&(b.top(), b.left())).unwrap());
    found[nth].center()
}

/// Whether a tip beside the pointer says it, and not only the page.
fn tip(w: &Window, at: Pos2, words: &str) -> bool {
    let near = Rect::from_center_size(at, Vec2::new(900.0, 130.0));
    w.nodes
        .iter()
        .any(|n| n.name.starts_with(words) && near.contains(n.rect.left_top()) && n.rect.top() > at.y)
}

fn focused(w: &Window) -> Option<Rect> {
    let id = w.ctx.memory(|m| m.focused())?;
    Some(w.ctx.read_response(id)?.rect)
}

fn focus_is_on(w: &Window, there: Rect) -> bool {
    focused(w).is_some_and(|focus| there.contains(focus.center()))
}

#[test]
fn a_lost_player_is_found_checked_and_brought_back_from_backups_on_two_screens() {
    let (mut w, root) = cluster("find-and-restore");
    let live = root.join("island");
    w.app.open_page(Page::Backups);
    w.settle();
    w.press("Restore a player");
    w.settle();
    assert!(w.app.page == Page::Players && w.app.tab == 5);
    assert_eq!(
        focused(&w).map(|r| r.center()),
        Some(w.boxes()[0].rect.center()),
        "the cursor waits in the search"
    );
    w.looks_checked("find-player", |w, look| {
        plain(w, look);
        assert!(w.find("ID not known").is_some() || w.size.y < 600.0, "{look}");
    });
    w.settle_at(USUAL, 1.0);
    w.press("Details of Bobbie (Rex)");
    w.looks_checked("find-player-details", plain);
    w.settle_at(USUAL, 1.0);
    w.press("Hide details of Bobbie (Rex)");
    let search = w.boxes()[0].rect.center();
    w.click(search);
    w.frame(vec![Event::Text("bob".into())]);
    w.settle();
    assert!(w.find("Check and restore Coral (Skye)").is_none());

    w.press("Check and restore Bobbie (Rex)");
    w.settle();
    assert!(says(&w, "Check and restore Bobbie (Rex)") && says(&w, &format!("ID {ID}")));
    assert!(
        w.boxes().is_empty(),
        "a known player's ID is not asked for, and the transfer details are closed"
    );
    assert!(
        says(
            &w,
            "Last seen on The Island PvE (The Island). Also seen on Ragnarok Cluster (Ragnarok)."
        ),
        "what the search filled in is told, as what it is"
    );
    assert!(w.find("Result").is_none(), "a check reads many files, so it waits to be asked for");
    w.looks_checked("check-start", plain);

    w.settle_at(USUAL, 1.0);
    w.press("Check now");
    until_shown(&mut w, "Result");
    // The page glides to it.
    w.settle();
    assert!(w.find("Ready to restore").is_some());
    let heading = w.named("Result").rect.center();
    assert_eq!(
        focused(&w).map(|r| r.center()),
        Some(heading),
        "a screen reader lands on the result"
    );
    assert!(
        w.find("Problems during the check (0)").is_none() && w.find("Copy summary").is_none(),
        "the evidence is folded away"
    );
    let test = w.named(BACKUP).rect;
    assert!(test.bottom() < w.size.y, "the next step shows without scrolling: {test:?}");
    w.looks_checked("check-ready", plain);

    whole(&mut w, "check-ready");
    w.press(BACKUP);
    until_shown(&mut w, "Tested, OK");
    // The review opens by itself. It still takes the tick and the red button.
    assert!(w.named("Restore this player").disabled);
    whole(&mut w, "check-review");
    // What a restore does is all in the open.
    for words in [
        "Bobbie (Rex)",
        "The Island PvE (The Island)",
        "Backup from Mon 21 Dec 2026, 14:02 (",
        "This player has no character on this server now.",
        "An earlier restore on this server can't be undone any more.",
        "Other players, tribes and transfers stay as they are.",
        "Anything the player did after Mon 21 Dec 2026, 14:02 is not in this backup.",
    ] {
        assert!(says(&w, words), "{words}");
    }
    w.press("Test details");
    w.settle();
    assert!(says(&w, "SHA-256") && says(&w, "checksum") && says(&w, "TheIsland_WP_21.12.2026_14.02.00.zip"));
    w.picture("check-review-details");
    w.press("Test details");
    w.settle();
    let profiles = || {
        let mut found = Vec::new();
        for dir in [w_saves(&live, "TheIsland_WP"), live.clone()] {
            if let Ok(entries) = std::fs::read_dir(dir) {
                found.extend(entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()));
            }
        }
        found.into_iter().filter(|n| n.ends_with(".arkprofile")).count()
    };
    assert_eq!(profiles(), 0, "looking and testing write nothing");
    w.press(TICK);
    w.press("Restore this player");
    until_shown(&mut w, "Result");
    let saves = w.app.engine.config().servers[0].saves_dir();
    assert_eq!(std::fs::read(saves.join(format!("{ID}.arkprofile"))).unwrap(), b"rescued");
    let words = "Bobbie (Rex) was restored on The Island PvE from Mon 21 Dec 2026, 14:02. Start the server and check in game. You can undo this under Backups, Undo last restore.";
    assert!(says(&w, words), "the message outlives the check that follows by itself");
    w.looks_checked("check-restored", plain);

    w.settle_at(USUAL, 1.0);
    w.press("Back to Find a player");
    w.settle();
    assert!(w.app.tab == 5 && w.boxes()[0].value == "bob");
    // The tab leads back to the search too.
    w.press("Check and restore Bobbie (Rex)");
    w.settle();
    assert!(w.app.tab == 6 && !says(&w, words), "another visit starts clean");
    assert_eq!(w.named("Find a player").selected, Some(true));
    w.press("Find a player");
    w.settle();
    assert_eq!(w.app.tab, 5);
}

#[test]
fn only_what_a_person_chose_is_told_as_the_way_a_player_went() {
    let (mut w, _root) = cluster("find-maps");
    w.app
        .start_survivor_investigation(ID, vec!["Bobbie".into()], Some("rag".into()), None);
    w.settle();
    assert!(says(&w, "Opened from Ragnarok Cluster (Ragnarok).") && !says(&w, "Came from"));
    w.app.open_find_player();
    w.settle();
    w.press("Check and restore Bobbie (Rex)");
    w.settle();
    assert!(says(&w, "Last seen on The Island PvE") && !says(&w, "Came from"));
    w.press("Transfer details");
    w.settle();
    assert!(says(&w, "Filled in with where the player was seen."));
    w.looks_checked("check-transfer", plain);
    w.settle_at(USUAL, 1.0);
    let at = picker(&w, 0);
    w.click(at);
    w.frames(3);
    w.press("Any server");
    w.settle();
    let at = picker(&w, 1);
    w.click(at);
    w.frames(3);
    w.press("The Island PvE (The Island)");
    w.settle();
    assert!(!says(&w, "Filled in with"));
    w.press("Transfer details");
    w.settle();
    assert!(says(&w, "Went to The Island PvE (The Island).") && !says(&w, "seen on"));
}

#[test]
fn the_keyboard_goes_on_at_the_check_and_comes_back_to_the_same_player() {
    let (mut w, _root) = cluster("find-focus");
    w.app.open_find_player();
    w.settle();
    w.press("Check and restore Coral (Skye)");
    w.frames(3);
    assert!(focus_is_on(&w, w.named("Check now").rect), "{:?}", focused(&w));
    w.key(Key::Tab, Modifiers::SHIFT);
    w.key(Key::Tab, Modifiers::NONE);
    w.app.quick_nav = Some(Default::default());
    w.frames(3);
    w.app
        .start_survivor_investigation(ID, vec!["Bobbie".into()], Some("island".into()), None);
    w.frames(3);
    assert!(!focus_is_on(&w, w.named("Check now").rect), "never from under a pop-up");
    w.app.quick_nav = None;
    w.frames(3);
    assert!(focus_is_on(&w, w.named("Check now").rect), "{:?}", focused(&w));
    w.press("Back to Find a player");
    w.frames(3);
    assert!(focus_is_on(&w, w.named("Check and restore Bobbie (Rex)").rect), "{:?}", focused(&w));
    // Someone the list doesn't have leads back to the search box.
    w.app
        .start_survivor_investigation("222e11a3b2c4d5e6f708192a3b4c5d6e", Vec::new(), None, None);
    w.frames(3);
    w.press("Back to Find a player");
    w.frames(3);
    assert!(focus_is_on(&w, w.boxes()[0].rect), "{:?}", focused(&w));
    // With no server to check, there is only the way back.
    w.app
        .start_survivor_investigation("222e11a3b2c4d5e6f708192a3b4c5d6e", Vec::new(), None, None);
    w.app.engine.config().servers.truncate(1);
    w.app.engine.live().truncate(1);
    w.frames(3);
    assert!(focused(&w).is_some());
}

#[test]
fn an_arabic_or_hebrew_name_can_be_read_on_every_screen() {
    let (mut w, root) = cluster("find-names");
    let (arabic, hebrew) = ("نور الدين", "נועה כהן");
    let other = "111e11a3b2c4d5e6f708192a3b4c5d6e";
    {
        let mut config = w.app.engine.config();
        config.servers[0].history = Arc::new(vec![
            seen(hebrew, "Rex 7", ID, "2026-12-21 14:10"),
            seen(arabic, "Survivor 0", other, "2026-12-20 21:30"),
        ]);
        config.servers[1].history = Arc::new(Vec::new());
        write_zip(
            &config.servers[0].backups_dir().join("TheIsland_WP_22.12.2026_09.30.00.zip"),
            Some("island"),
            &[("TheIsland_WP.ark", b"world"), (&format!("{other}.arkprofile"), b"rescued")],
        );
    }
    let _ = &root;
    let turned = |name: &str| name.chars().rev().collect::<String>();
    w.app.open_find_player();
    w.lines = Some(Vec::new());
    w.looks_checked("names-find-player", plain);
    w.settle_at(USUAL, 1.0);
    // Segoe UI has these letters. The Linux build's own fonts don't.
    let reads = |w: &Window, words: &str| !cfg!(windows) || w.lines.as_ref().unwrap().iter().any(|line| line.contains(words));
    assert!(reads(&w, &format!("{} (Rex 7)", turned(hebrew))));
    assert!(reads(&w, &format!("{} (Survivor 0)", turned(arabic))));
    for (name, survivor, made) in [
        (hebrew, "Rex 7", "Mon 21 Dec 2026, 14:02"),
        (arabic, "Survivor 0", "Tue 22 Dec 2026, 09:30"),
    ] {
        let look = if name == hebrew { "hebrew" } else { "arabic" };
        w.press(&format!("Check and restore {name} ({survivor})"));
        w.settle();
        let title = format!("Check and restore {} ({survivor})", turned(name));
        assert!(reads(&w, &title), "{:?}", w.lines);
        assert!(says(&w, &format!("Check and restore {name} ({survivor})")), "spoken as written");
        w.press("Check now");
        until_shown(&mut w, "Result");
        w.settle();
        w.press(&format!("Test backup from {made}"));
        until_shown(&mut w, "Tested, OK");
        whole(&mut w, &format!("names-review-{look}"));
        w.press(TICK);
        w.press("Restore this player");
        until_shown(&mut w, "Result");
        assert!(
            reads(&w, &format!("{} ({survivor}) was restored on The Island PvE", turned(name))),
            "{:?}",
            w.lines
        );
        w.looks_checked(&format!("names-restored-{look}"), plain);
        w.settle_at(Vec2::new(1280.0, 1600.0), 1.0);
        w.press("Back to Find a player");
        w.settle();
    }
    w.press("History");
    w.settle();
    assert!(reads(&w, &format!("{} (Rex 7)", turned(hebrew))));
}

fn w_saves(folder: &std::path::Path, map: &str) -> std::path::PathBuf {
    folder.join("ShooterGame/Saved/SavedArks").join(map)
}

#[test]
fn someone_no_server_has_seen_can_still_be_looked_for() {
    let (mut w, _root) = cluster("find-nobody");
    w.app.open_page(Page::Players);
    w.settle();
    w.press("Find a player");
    w.settle();
    let search = w.boxes()[0].rect.center();
    w.click(search);
    w.frame(vec![Event::Text("Tribe of Ash".into())]);
    w.settle();
    assert!(w.find("No matching players").is_some());
    assert!(w.find("Check and restore").is_none(), "words are not an ID");
    w.press("Search this server's backups");
    w.settle();
    assert!(matches!(&w.app.dialog, Some(Dialog::FindPlayer { term, endpoint, .. }) if term == "Tribe of Ash" && endpoint == "island"));
    assert!(w.find("Check everything").is_none());
    w.app.dialog = None;
    w.frames(3);
    w.press("Clear search");
    let unseen = "222e11a3b2c4d5e6f708192a3b4c5d6e";
    let search = w.boxes()[0].rect.center();
    w.click(search);
    w.frame(vec![Event::Text(unseen.into())]);
    w.settle();
    w.looks_checked("find-player-no-match", plain);
    w.settle_at(USUAL, 1.0);
    w.press("Search this server's backups");
    w.settle();
    w.looks_checked("find-in-backups", plain);
    w.settle_at(USUAL, 1.0);
    w.press("Check everything");
    w.settle();
    assert!(w.app.dialog.is_none() && w.app.tab == 6 && says(&w, &format!("ID {unseen}")));
    w.press("Find a player");
    w.settle();
    w.press("Check and restore");
    w.settle();
    assert!(w.app.tab == 6 && says(&w, "Check and restore a player") && says(&w, &format!("ID {unseen}")));
    w.press("Check now");
    until_shown(&mut w, "No backup of this player was found.");
    w.looks_checked("check-no-backup", plain);
    w.settle_at(USUAL, 1.0);
    w.press("Search this server's backups");
    w.settle();
    assert!(matches!(&w.app.dialog, Some(Dialog::FindPlayer { term, .. }) if term == unseen));
}

#[test]
fn everything_in_the_way_is_on_screen_and_unread_places_open_what_was_checked() {
    let (mut w, root) = cluster("find-blocked");
    std::fs::write(root.join("cluster-shared/clusters/alpha").join(ID), b"on the way").unwrap();
    let backups = w.app.engine.config().servers[0].backups_dir();
    std::fs::write(backups.join("TheIsland_WP_20.12.2026_14.02.00.zip"), b"not a zip").unwrap();
    w.app.engine.live()[0].state = State::Busy;
    w.app
        .start_survivor_investigation(ID, vec!["Bobbie".into()], Some("island".into()), Some("rag".into()));
    w.settle();
    w.press("Check now");
    until_shown(&mut w, "Result");
    assert!(w.find("Not ready to restore").is_some());
    for reason in [
        "The player may be between servers: ",
        "Servers are still running: ",
        "Some places couldn't be read: ",
    ] {
        assert!(says(&w, reason), "{reason}");
    }
    assert!(
        !says(&w, "Stop every server in this check, then"),
        "what to do about running servers is said once"
    );
    assert!(says(&w, "Checked 2 servers, "));
    assert!(w.find("Copy summary").is_some(), "a place that couldn't be read opens the evidence");
    assert!(w.find("What was checked (1 couldn't be read)").is_some());
    assert!(w.named("Open in Backups").disabled);
    w.looks_checked("check-blocked", |_, _| {});
    for (look, width) in [("860", 860.0), ("1280", 1280.0)] {
        w.settle_at(Vec2::new(width, 2600.0), 1.0);
        w.picture(&format!("check-blocked-whole-{look}"));
    }
}

fn connected(operations: &[&str]) -> (Window, Receiver<Command>) {
    let (app, commands) = client::live_host(operations, json!({}));
    let mut w = Window::new();
    super::theme::apply(&w.ctx);
    w.app = app;
    w.settle_at(USUAL, 1.0);
    {
        let mut view = lock(&w.app.client.as_ref().unwrap().session.view);
        for (id, name, map) in [
            ("one", "The Island PvE", "TheIsland_WP"),
            ("two", "Ragnarok Cluster", "Ragnarok_WP"),
        ] {
            let server = crate::config::Server {
                name: name.into(),
                map: map.into(),
                ..Default::default()
            };
            let settings = crate::host::api::mirror::settings_of(&server);
            let revisions: serde_json::Map<_, _> = settings.keys().map(|g| (g.clone(), json!("r1"))).collect();
            view.settings
                .insert(id.into(), json!({"settings": settings, "revisions": revisions}));
        }
        view.generation += 1;
    }
    w.app.open_server(1);
    (w, commands)
}

const ALL: [&str; 8] = [
    "playerHistory",
    "players",
    "survivorInvestigate",
    "survivorRecovery",
    "backupRestore",
    "backupPlayerSearch",
    "backups",
    "jobs",
];

fn answer(w: &Window, commands: &Receiver<Command>, operation: &str, result: serde_json::Value) {
    let key = commands
        .try_iter()
        .find_map(|c| match c {
            Command::Preview { key, operation: o, .. } if o == operation => Some(key),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{operation} was not asked for"));
    let at = Instant::now();
    lock(&w.app.client.as_ref().unwrap().session.view)
        .reads
        .insert(key, Fetched { at, result: Ok(result) });
}

#[test]
fn a_hosts_backups_say_why_they_are_kept_and_the_page_says_how_a_wipe_goes() {
    use crate::remote_host::{CommandRecord, Outcome};
    let (mut w, _commands) = connected(&["backups", "backupRestore", "backupTest", "wipe", "jobs"]);
    let row = |day: u32, kind: &str, kept: Option<&str>| {
        let mut row = json!({"fileName": format!("Ragnarok_WP_{day:02}.12.2026_04.00.00.zip"), "utc": format!("2026-12-{day:02}T04:00:00Z"),
            "sizeBytes": 63_500_000, "kind": kind, "owner": "this_server", "incomplete": false, "verified": true});
        if let Some(kept) = kept {
            row["keptFor"] = json!(kept);
        }
        row
    };
    let rows = [
        row(24, "timed", Some("after_world_shrank")),
        row(23, "timed", Some("world_shrank")),
        row(22, "timed", Some("before_update")),
        row(21, "manual", None),
        row(20, "timed", Some("said by a newer host")),
    ];
    let list = |rows: &[serde_json::Value]| Fetched {
        at: Instant::now() + Duration::from_secs(600),
        result: Ok(json!({"hostId": "stub-host", "profileId": "two", "backups": rows})),
    };
    let view = w.app.client.as_ref().unwrap().session.view.clone();
    lock(&view).reads.insert("backups:two".into(), list(&rows));
    w.app.open_page(Page::Backups);
    let labels = [
        "Kept: before the world shrank",
        "Kept: before an update",
        "Kept: after the world shrank",
    ];
    w.lines = Some(Vec::new());
    w.looks_checked("host-backups-kept", |w, look| {
        let named = |n: &&Node| n.name.starts_with("Ragnarok_WP_") && n.rect.is_positive();
        let squeezed = w.nodes.iter().filter(named).find(|n| n.rect.width() < 40.0);
        assert!(squeezed.is_none(), "{look}: no room for {:?}", squeezed.map(|n| (&n.name, n.rect)));
        let lines = w.lines.as_ref().unwrap();
        assert!(
            lines.iter().any(|line| line.contains("24 Dec 2026, ") && !line.contains('…')),
            "{look}: a backup's time is cut off: {lines:?}"
        );
        assert!(w.nodes.iter().filter(named).count() >= 4, "{look}");
        for label in labels {
            let marks: Vec<_> = w.nodes.iter().filter(|n| n.name == label && n.rect.is_positive()).collect();
            assert_eq!(marks.len(), 1, "{look}: {label}");
            let mark = marks[0].rect;
            let over = w.nodes.iter().find(|n| {
                let shown = matches!(n.role, Role::Label | Role::Button) && n.rect.is_positive() && !n.name.is_empty();
                shown && n.name != label && n.rect.shrink(1.0).intersects(mark.shrink(1.0))
            });
            assert!(over.is_none(), "{look}: {label} is on {:?}", over.map(|n| (&n.name, n.rect, mark)));
        }
    });
    // A host from before the reasons were sent, or a list with none, is as it was.
    w.settle_at(Vec2::new(860.0, 620.0), 1.0);
    lock(&view)
        .reads
        .insert("backups:two".into(), list(&[rows[3].clone(), rows[4].clone()]));
    w.settle();
    assert!(labels.iter().all(|label| w.find(label).is_none()) && w.find("Manual").is_some());

    lock(&view).commands.push(CommandRecord::accepted_for_test("two", "wipe", "job"));
    w.looks_checked("host-wipe-going", |w, look| {
        assert!(says(w, "Working on it. How it ended will show here."), "{look}");
    });
    lock(&view).commands[0].ended = Some(Err("The world couldn't be backed up first, so nothing was wiped.".into()));
    w.looks_checked("host-wipe-failed", |w, look| assert!(says(w, "so nothing was wiped"), "{look}"));
    lock(&view).commands[0].ended = Some(Ok(()));
    w.settle();
    assert!(!says(&w, "Working on it") && !says(&w, "nothing was wiped"));
    {
        let mut view = lock(&view);
        (view.commands[0].ended, view.commands[0].outcome) = (None, Outcome::Unknown);
    }
    w.settle();
    assert!(says(
        &w,
        "The wipe may still be going on, so look at the server before trying again."
    ));
    assert!(w.find("Check outcome").is_some());
}

#[test]
fn a_host_uses_the_same_two_screens_and_keeps_the_last_result_while_it_is_away() {
    let (mut w, commands) = connected(&ALL);
    w.app.open_page(Page::Backups);
    w.settle();
    w.press("Restore a player");
    w.settle();
    assert!(w.app.page == Page::Players && w.app.tab == 5);
    w.app
        .start_survivor_investigation(ID, vec!["Bobbie".into(), "Rex".into()], Some("two".into()), None);
    w.settle();
    assert!(says(&w, "On Box"));
    w.press("Check now");
    answer(&w, &commands, "survivorInvestigate", ready_report());
    until_shown(&mut w, "Result");
    assert!(w.find("Ready to restore").is_some() && w.find(BACKUP).is_none());
    assert!(!w.named("Review and restore").disabled);
    assert!(says(&w, "Restore from the tested backup below"), "it is tested already");
    w.looks_checked("host-check-ready", plain);
    whole(&mut w, "host-check-ready");
    lock(&w.app.client.as_ref().unwrap().session.view).machine.conn = Conn::Reconnecting {
        next_try: Instant::now() + Duration::from_secs(60),
        why: "no answer".into(),
    };
    w.settle();
    assert!(w.find("Result").is_some(), "what was found can still be read");
    for button in ["Check again", "Test a downloaded copy", "Open in Backups"] {
        assert!(w.named(button).disabled, "{button}");
    }
    assert!(w.find("Review and restore").is_none_or(|b| b.disabled));
    let away = w.app.client_why("survivorInvestigate").unwrap();
    let at = w.named("Check again").rect.center();
    hover(&mut w, at);
    // The time left counts down, so only what comes before it stays the same.
    let start = away.split(|c: char| c.is_ascii_digit()).next().unwrap();
    assert!(start.len() > 10 && tip(&w, at, start), "{away}");
    w.looks_checked("host-check-away", plain);

    w.settle_at(USUAL, 1.0);
    lock(&w.app.client.as_ref().unwrap().session.view).machine.conn = Conn::Denied("Access refused".into());
    w.settle();
    assert!(
        w.find("Result").is_none(),
        "an account that lost its access sees nothing it had read"
    );
}

const WAITS: &str = "This server's backup starts when the ones being made have finished.";
const KEEP: &str = "Keep the new world for The Island PvE";

/// The first server of a connected host, with a backup in line and a world that shrank.
fn waiting_and_lost(operations: &[&str]) -> (Window, Receiver<Command>) {
    let (mut w, commands) = connected(operations);
    for (key, body) in [
        (
            "backups:one",
            json!({"backups": [], "listingComplete": true, "backupBusy": false, "backupWaiting": true}),
        ),
        (
            "checks:one",
            json!({"checks": [{
                "id": "world-shrank:432013312:one", "level": "problem", "appWide": false,
                "text": "The Island PvE's world shrank from 412.0 MB to 38.0 MB, so its older backups are being kept. If you didn't start it over, restore one made before Mon 21 Dec 14:02.",
                "fix": {"kind": "open_backups", "label": "Open Backups", "permission": null},
                "later": "Keep the new world"
            }]}),
        ),
    ] {
        lock(&w.app.client.as_ref().unwrap().session.view).reads.insert(
            key.into(),
            Fetched {
                at: Instant::now(),
                result: Ok(body),
            },
        );
    }
    w.app.open_server(0);
    w.app.open_page(Page::Backups);
    w.settle();
    (w, commands)
}

fn asked(commands: &Receiver<Command>) -> Vec<(&'static str, String, serde_json::Value)> {
    let changes = commands.try_iter().filter_map(|c| match c {
        Command::Call(call) => Some((call.operation, call.path, call.body)),
        Command::Preview { operation, path, body, .. } => Some((operation, path, body)),
        _ => None,
    });
    changes.filter(|(operation, ..)| operation.starts_with("backup")).collect()
}

const ANSWERS: [&str; 7] = [
    "backups",
    "backupCreate",
    "backupRestore",
    "checks",
    "applyCheckFix",
    "backupCancel",
    "backupKeepWorld",
];

#[test]
fn a_waiting_backup_is_cancelled_and_a_new_world_kept_from_a_connected_pc() {
    let (mut w, commands) = waiting_and_lost(&ANSWERS);
    assert!(says(&w, WAITS));
    w.looks("host-backup-waiting", |_| {});
    w.settle_at(USUAL, 1.0);
    asked(&commands);
    w.press("Cancel backup");
    let sent = asked(&commands);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(
        (sent[0].0, sent[0].1.as_str()),
        ("backupCancel", "/api/host/1/profiles/one/backups/cancel")
    );

    w.app.open_page(Page::Overview);
    w.settle();
    w.looks("host-world-shrank", |_| {});
    w.settle_at(USUAL, 1.0);
    let at = w.named(KEEP).rect.center();
    hover(&mut w, at);
    assert!(tip(&w, at, "Use the normal backup limits again"));
    while commands.try_recv().is_ok() {}
    w.press(KEEP);
    answer(
        &w,
        &commands,
        "backupKeepWorld",
        json!({"plan": {
            "id": "plan-7",
            "targets": {"profileId": "one", "name": "The Island PvE", "state": "stopped", "playersOnline": 0},
            "warnings": [
                "The Island PvE's world shrank from 412.0 MB to 38.0 MB. Keep the new world only if you started it over.",
                "This uses the normal backup limits again, so later backups can push out those made before Mon 21 Dec 14:02. If the world was lost, restore one of them instead."
            ]
        }}),
    );
    until_shown(&mut w, "Keep the new world on Box");
    assert!(says(&w, "Keep the new world of The Island PvE"));
    w.looks("host-keep-world", |_| {});
    w.settle_at(USUAL, 1.0);
    assert!(asked(&commands).is_empty(), "nothing is changed before the question is answered");
    w.press("Keep the new world on Box");
    let sent = asked(&commands);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].1, "/api/host/1/profiles/one/backups/keep-world/execute");
    assert_eq!(sent[0].2["planId"], "plan-7");
}

#[test]
fn a_host_or_key_that_cannot_cancel_or_keep_says_so() {
    // An older host shows what it always did.
    let (mut w, commands) = waiting_and_lost(&ANSWERS[..5]);
    assert!(says(&w, WAITS) && w.find("Cancel backup").is_none());
    w.app.open_page(Page::Overview);
    w.settle();
    assert!(w.find(KEEP).is_none());
    let link = w.named("Keep the new world");
    assert!(link.disabled);
    let at = link.rect.center();
    hover(&mut w, at);
    assert!(tip(&w, at, "Do this on Box itself."));

    // A key that may not.
    let (mut w, _refused) = waiting_and_lost(&ANSWERS);
    let refused = ["backupCancel", "backupKeepWorld"].map(str::to_owned);
    lock(&w.app.client.as_ref().unwrap().session.view).refused_operations = refused.into();
    w.settle();
    assert!(w.named("Cancel backup").disabled);
    w.app.open_page(Page::Overview);
    w.settle();
    assert!(w.named(KEEP).disabled);
    assert!(asked(&commands).is_empty());
}

#[test]
fn a_host_that_cannot_check_players_says_what_it_needs() {
    let (mut w, commands) = connected(&["playerHistory", "backups"]);
    w.app.page = Page::Players;
    w.app.tab = 5;
    w.settle();
    let reads: Vec<_> = commands
        .try_iter()
        .filter_map(|c| match c {
            Command::Read { key, path, .. } if path.contains("/players/history") => Some((key, path)),
            _ => None,
        })
        .collect();
    for (key, path) in reads {
        let profile = path.split('/').nth(5).unwrap().to_owned();
        let result = Ok(json!({"profileId": profile, "partial": false, "players": [
            {"name": "Bobbie", "profile": "Rex", "id": ID, "firstSeen": "2026-12-01 10:00", "lastSeen": "2026-12-21 14:10", "sessions": 3}
        ]}));
        let at = Instant::now();
        lock(&w.app.client.as_ref().unwrap().session.view)
            .reads
            .insert(key, Fetched { at, result });
    }
    until_shown(&mut w, "Check and restore Bobbie (Rex)");
    let button = w.named("Check and restore Bobbie (Rex)");
    assert!(button.disabled);
    let at = button.rect.center();
    // The host's own reason: it may be the account that isn't allowed to, and not the Hub that is old.
    let why = w.app.client_why("survivorInvestigate").unwrap();
    assert!(!says(&w, &why));
    hover(&mut w, at);
    assert!(says(&w, &why), "{why}");
    w.app.tab = 6;
    w.settle();
    assert!(says(&w, &why), "{why}");
    let at = w.named("Check now").rect.center();
    hover(&mut w, at);
    assert!(tip(&w, at, &why), "{why}");
    w.app.tab = 5;
    w.settle();
    // The backups of a server can still be searched, with the words already typed.
    let search = w.boxes()[0].rect.center();
    w.click(search);
    w.frame(vec![Event::Text("Ash".into())]);
    w.settle();
    w.press("Search this server's backups");
    w.settle();
    assert!(w.app.page == Page::Backups && w.app.tab == 0);
}

#[test]
fn a_hosts_backup_list_and_dashboard_fit_every_window() {
    let (mut w, _commands) = connected(&[ALL.as_slice(), &["backupTest"]].concat());
    let row = |file: &str, utc: &str, kind: &str| json!({"fileName": file, "utc": utc, "sizeBytes": 5_000_000, "kind": kind, "owner": "this_server", "verified": true});
    lock(&w.app.client.as_ref().unwrap().session.view).reads.insert(
        "backups:two".into(),
        Fetched {
            at: Instant::now(),
            result: Ok(json!({"hostId": "stub-host", "profileId": "two", "backups": [
                row("Ragnarok_WP 2026-10-01 09.59.58.zip", "2026-09-30T23:59:58Z", "manual"),
                row("Ragnarok_WP 2026-09-30 22.00.00.zip", "2026-09-30T12:00:00Z", "timed"),
            ]})),
        },
    );
    w.app.open_page(Page::Backups);
    let fits = |w: &Window| {
        for node in w.nodes.iter().filter(|n| n.focusable && n.rect.is_positive()) {
            assert!(node.rect.right() <= w.size.x + 0.5, "{:?} is cut off", node.name);
        }
    };
    w.looks("host-backups", |w| {
        fits(w);
        assert!(says(w, "Manual") && !says(w, "23:59:58Z"));
    });
    w.app.view = View::Home;
    w.looks("host-dashboard", |w| fits(w));
}

#[test]
fn a_backup_folder_that_cannot_be_read_is_never_called_empty() {
    let (mut w, _root) = cluster("find-unreadable");
    let server = w.app.engine.config().servers[0].clone();
    let folder = server.backups_dir();
    let search = |w: &mut Window| {
        w.app.dialog = Some(Dialog::find_player(0, &server.endpoint, "nobody"));
        w.frames(3);
        until_shown(w, "Close");
        let end = Instant::now() + Duration::from_secs(15);
        while matches!(&w.app.dialog, Some(Dialog::FindPlayer { found: None, .. })) {
            assert!(Instant::now() < end, "the search never ended");
            w.frame(Vec::new());
            std::thread::sleep(Duration::from_millis(10));
        }
        w.frames(3);
    };
    search(&mut w);
    assert!(says(
        &w,
        "No backup has anyone by that name or ID. Names only work for players the Hub has seen join, so try the ID."
    ));

    let kept = folder.with_extension("kept");
    std::fs::rename(&folder, &kept).unwrap();
    // A file in its place can't be opened as a folder, like one on a share that is away or refuses.
    std::fs::write(&folder, "").unwrap();
    w.looks("find-player-closed", search);
    assert!(!says(&w, "No backup has anyone") && !says(&w, "no backups yet"));
    assert!(says(&w, "The backup folder can't be opened, so no backup was searched."));
    w.press("Choose backup folder");
    w.frames(3);
    assert!(w.app.dialog.is_none());
    assert!(w.app.view == View::Server(0) && w.app.page == Page::Backups && w.app.tab == 3);

    std::fs::remove_file(&folder).unwrap();
    w.looks("find-player-no-backups", search);
    assert!(says(&w, "This server has no backups yet.") && w.find("Choose backup folder").is_none());
}

#[test]
fn what_was_found_stays_when_part_of_the_backup_folder_cannot_be_read() {
    let (mut w, _root) = cluster("find-partly");
    let server = w.app.engine.config().servers[0].clone();
    let stop = std::sync::atomic::AtomicBool::new(false);
    let show = |w: &mut Window, term: &str| {
        let mut search = crate::backup::find_player(&server.backups_dir(), &server.backups_dir(), &[term.to_string()], &stop);
        search.looked = crate::backup::Looked::Partly;
        search.why = "The network path was not found. (os error 53)".into();
        w.app.dialog = Some(Dialog::find_player(0, &server.endpoint, term));
        if let Some(Dialog::FindPlayer { search_now, found, .. }) = &mut w.app.dialog {
            (*search_now, *found) = (false, Some(search));
        }
        w.frames(3);
    };
    w.looks("find-player-partly", |w| show(w, ID));
    show(&mut w, ID);
    assert!(says(
        &w,
        "Part of the backup folder couldn't be read, so some backups weren't searched."
    ));
    assert!(
        w.nodes.iter().any(|n| n.name.starts_with("Restore")),
        "what was found can still be brought back"
    );
    show(&mut w, "nobody");
    assert!(says(
        &w,
        "No backup that could be read has anyone by that name or ID. Names only work for players the Hub has seen join, so try the ID."
    ));
}

#[test]
fn a_host_says_when_its_backup_folder_could_not_be_searched() {
    let (mut w, commands) = connected(&["backups", "backupPlayerSearch"]);
    lock(&w.app.client.as_ref().unwrap().session.view).reads.insert(
        "backups:two".into(),
        Fetched {
            at: Instant::now() + Duration::from_secs(600),
            result: Ok(json!({"hostId": "stub-host", "profileId": "two", "backups": []})),
        },
    );
    w.app.open_page(Page::Backups);
    w.app.client_search_backups_for("Rex");
    w.frames(3);
    let hit = json!([{"backupFileName": "Ragnarok_WP_24.12.2026_04.00.00.zip", "file": format!("{ID}.arkprofile"), "who": "Rex"}]);
    answer(&w, &commands, "backupPlayerSearch", json!({"results": [], "folder": "closed"}));
    let checked = |w: &mut Window, look: &str| {
        for node in w.nodes.iter().filter(|n| n.focusable && n.rect.is_positive()) {
            assert!(node.rect.right() <= w.size.x + 0.5, "{look}: {:?} is cut off", node.name);
        }
        assert!(w.find("Choose backup folder").is_none(), "{look}: it is on the server PC");
    };
    w.looks_checked("host-search-closed", |w, look| {
        checked(w, look);
        assert!(says(w, "The backup folder on the server PC can't be opened"), "{look}");
        assert!(!says(w, "Nothing matches") && !says(w, "No backup has"), "{look}");
    });
    w.app.client_search_backups_for("Rex");
    w.frames(3);
    let body = json!({"results": hit, "folder": "partly", "unreadableArchives": 2});
    answer(&w, &commands, "backupPlayerSearch", body);
    w.looks_checked("host-search-partly", |w, look| {
        checked(w, look);
        assert!(
            says(w, "some backups weren't searched") && says(w, "2 backups couldn't be read."),
            "{look}"
        );
        assert!(says(w, "Rex in Ragnarok_WP_24.12.2026"), "{look}: what was found stays");
    });
}
