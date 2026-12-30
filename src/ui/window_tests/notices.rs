//! The bell after a bad night: something else wrong with each server.
use super::*;
use crate::config::{DownMark, Server};
use crate::engine::{ApiWait, DownRun};

const LONG: &str = "The Fellowship of the Extinction Survivors, 5x harvest, no wipe, all maps cluster";

/// A window with one installed server for each of `names`.
pub(super) fn installed(root: &std::path::Path, names: &[&str]) -> Window {
    let w = Window::new();
    let steam = root.join("steamcmd.exe");
    std::fs::write(&steam, "").unwrap();
    while w.app.engine.config().servers.len() < names.len() {
        w.app.engine.add_server(Server::default());
    }
    let mut config = w.app.engine.config();
    config.steamcmd_path = steam.to_string_lossy().into_owned();
    config.servers.truncate(names.len());
    for (at, (server, name)) in config.servers.iter_mut().zip(names).enumerate() {
        server.name = (*name).into();
        server.session_name = (*name).into();
        server.map = crate::import::MAPS[at % 10].into();
        server.folder = root.join(format!("s{at}")).to_string_lossy().into_owned();
        (server.port, server.rcon_port) = (7777 + 2 * at as u16, 27020 + at as u16);
        server.rcon_password = "made-up".into();
        std::fs::create_dir_all(server.win64()).unwrap();
        std::fs::write(server.server_exe(), "").unwrap();
    }
    drop(config);
    w.app.engine.live().truncate(names.len());
    w
}

fn down(w: &mut Window, at: usize, mark: DownMark) {
    let endpoint = w.app.engine.config().servers[at].endpoint.clone();
    w.app.engine.config().mark_down(&endpoint, mark);
    w.app.engine.live()[at].down = Some(DownRun::before(0));
}

fn wait(build: &str, until: Option<Instant>) -> Option<ApiWait> {
    Some(ApiWait {
        build: Some(build.into()),
        until,
        missing: None,
        checked: Instant::now(),
        peers: true,
        told: false,
    })
}

const NAMES: [&str; 12] = [
    "The Island PvE",
    "Ragnarok",
    LONG,
    "Scorched Earth",
    "Aberration",
    "Extinction",
    "Genesis",
    "Astraeos",
    "The Center",
    "Valguero",
    "Lost Colony",
    "Club ARK",
];

/// Something else wrong with each of twelve servers.
fn bad_night(root: &std::path::Path) -> Window {
    let mut w = installed(root, &NAMES);
    let now = chrono::Local::now().timestamp_millis();
    let went = |hours: i64| now - hours * 3_600_000;
    down(
        &mut w,
        0,
        DownMark {
            at: went(3),
            ran: 11_520,
            ..DownMark::default()
        },
    );
    down(
        &mut w,
        1,
        DownMark {
            at: went(2),
            ran: 40,
            early: true,
            no_api_build: true,
            ..DownMark::default()
        },
    );
    down(
        &mut w,
        2,
        DownMark {
            at: went(1),
            ran: 5,
            early: true,
            world_damaged: true,
            ..DownMark::default()
        },
    );
    down(
        &mut w,
        4,
        DownMark {
            at: went(5),
            planned: true,
            told: true,
            ..DownMark::default()
        },
    );
    w.app.engine.config().servers[3].auto_start = true;
    {
        let mut config = w.app.engine.config();
        config.servers[7].auto_update = true;
        config.servers[8].auto_update = true;
    }
    let mut live = w.app.engine.live();
    (live[3].quick_deaths, live[3].quick_death_wait) = (6, Duration::from_secs(3 * 3600));
    live[5].state = State::Running;
    live[5].applied_line = "Extinction_WP?listen".into();
    live[5].wrong_map = Some(("TheIsland_WP".into(), true));
    live[6].shrank = Some(crate::backup::Shrank {
        was: 412 << 20,
        now: 38 << 20,
        since: chrono::Local::now() - chrono::Duration::hours(9),
        kept: 1 << 30,
        trimmed: false,
        at_start: false,
        dinos: false,
    });
    live[7].update_failed = true;
    live[7].update_backup_failed = Some((chrono::Local::now(), "D: has 2.1 GB free and a backup needs about 4.0 GB.".into()));
    live[7].next_update_check = Some(Instant::now() + Duration::from_secs(9000));
    (live[8].update_available, live[8].api_wait) = (true, wait("23456789", None));
    live[9].no_room = Some(crate::backup::NoRoom {
        drive: "D:".into(),
        free: 2 << 30,
        need: 4 << 30,
    });
    live[10].line_stopped = Some((chrono::Local::now(), 4));
    live[11].update_available = true;
    drop(live);
    w
}

/// Each row's own buttons, one by one, as a click on them lands. Start is left out: it would start a game.
#[test]
fn every_button_in_the_bell_leads_where_it_says() {
    let root = own_dir("bell-buttons");
    let mut w = bad_night(&root);
    w.app.engine.live()[10].world_damaged = true;
    w.app.engine.refresh_check_issues();
    let issues = w.app.engine.check_issues();
    w.app.notices_open = true;
    w.frames(3);
    for name in &NAMES[..2] {
        assert!(w.find(&format!("Start {name}")).is_some(), "{name} can be started beside its log");
    }
    let pages = [
        ("Open log", Page::Console, 2),
        ("Open backups", Page::Backups, 0),
        ("Backup options", Page::Backups, 3),
        ("Open mods", Page::Mods, 0),
        ("Open alerts", Page::Alerts, 0),
    ];
    let mut pressed = std::collections::BTreeMap::new();
    for issue in issues.iter() {
        let also = crate::checks::also(&w.app.engine.config(), issue);
        for fix in issue.fix.iter().chain(&also).filter(|fix| fix.opens()) {
            w.app.engine.set_check_issues_for_test(vec![issue.clone()]);
            (w.app.view, w.app.notices_open) = (View::Home, true);
            w.frames(3);
            let (label, page, tab) = pages.into_iter().find(|(label, ..)| *label == fix.label()).expect("a known button");
            let at = issue.servers[0];
            // One row for many servers names none of them.
            let button = format!("{label} for {}", NAMES[at]);
            w.press(if label == "Open alerts" { label } else { &button });
            assert!(
                w.app.view == View::Server(at) && w.app.page == page && w.app.tab == tab,
                "{label}: {}",
                issue.text
            );
            *pressed.entry(label).or_insert(0) += 1;
        }
    }
    assert_eq!(
        pressed.into_iter().collect::<Vec<_>>(),
        [
            ("Backup options", 2),
            ("Open alerts", 1),
            ("Open backups", 3),
            ("Open log", 5),
            ("Open mods", 1)
        ]
    );

    for link in [
        "Dismiss The Island PvE crashed",
        "Dismiss Ragnarok didn't start",
        "Leave Aberration stopped",
        "Dismiss Lost Colony update failed",
    ] {
        let issue = issues
            .iter()
            .find(|issue| link.contains(NAMES[issue.servers[0]]) && issue.later().is_some());
        let issue = issue.expect("the row").clone();
        w.app.engine.set_check_issues_for_test(vec![issue.clone()]);
        (w.app.view, w.app.notices_open) = (View::Home, true);
        w.frames(3);
        w.press(link);
        w.app.engine.refresh_check_issues();
        assert!(
            w.app.engine.check_issues().iter().all(|left| left.id != issue.id),
            "{link} keeps it away"
        );
    }
}

#[test]
fn a_server_that_stays_off_a_failed_build_says_so_in_the_bell() {
    let root = own_dir("bell-held");
    let mut w = installed(&root, &NAMES[..3]);
    w.app
        .engine
        .config()
        .servers
        .iter_mut()
        .for_each(|server| server.auto_update = true);
    let first = w.app.engine.config().servers[0].endpoint.clone();
    for entry in w.app.engine.live().iter_mut().skip(1) {
        entry.update_available = true;
        entry.first_wait = Some(crate::engine::FirstWait {
            endpoint: first.clone(),
            build: Some("23456789".into()),
            until: Instant::now() + Duration::from_secs(3600),
        });
    }
    w.app.engine.refresh_check_issues();
    w.looks("bell-held", |w| {
        w.app.notices_open = true;
        w.frames(3);
    });
    w.app.notices_open = true;
    w.frames(3);
    assert!(w
        .nodes
        .iter()
        .any(|n| n.name.contains("It waits because another server didn't come up on the new version")));
}
