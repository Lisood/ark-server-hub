//! Every way into a player's restore, and exactly what each one asks for. The layout may change; these may not.
use super::tests::EOS_ID;
use super::*;
use crate::remote_host::{lock, Command, Fetched};
use crate::ui::dialogs::Dialog;
use crate::ui::tests::{click_named, draw_headless, test_app, Drawn, TALL};
use crate::ui::{App, Page, View};
use chrono::TimeZone;
use serde_json::{json, Value};
use std::time::Instant;

const PICK: &str = "Check and restore Bobbie (Rex)";
const RUN: &str = "Check now";
const REVIEW_ON_HOST: &str = "Review and restore";
const PLAYER_MENU: &str = "Check and restore...";
/// The two screens: finding a player, and checking the one picked.
const SEARCH: usize = 5;
const CHECK: usize = 6;

fn seen(name: &str, profile: &str, last: &str) -> Arc<Vec<HistoryEntry>> {
    Arc::new(vec![HistoryEntry {
        name: name.into(),
        profile: profile.into(),
        id: EOS_ID.into(),
        first_seen: "2026-12-01 10:00".into(),
        last_seen: last.into(),
        sessions: 2,
    }])
}

/// Two stopped maps in one cluster that both know the player, the second one last.
fn local(ctx: &egui::Context) -> (App, String, String) {
    let app = test_app(ctx);
    let ends = {
        let mut config = app.engine.config();
        for server in &mut config.servers {
            server.cluster_id = "alpha".into();
            // Named so the menus offer their backups; nothing is read from it here.
            server.backup_dir = "backups-that-are-not-there".into();
        }
        config.servers[0].history = seen("Bobbie", "Rex", "2026-12-20 10:00");
        config.servers[1].history = seen("Bobbie", "Rex", "2026-12-21 14:02");
        (config.servers[0].endpoint.clone(), config.servers[1].endpoint.clone())
    };
    (app, ends.0, ends.1)
}

fn players(ctx: &egui::Context, app: &mut App) -> Drawn {
    draw_headless(ctx, TALL, vec![], &mut |ui| app.players_page(ui, 0))
}

fn press(ctx: &egui::Context, app: &mut App, name: &str) -> Drawn {
    click_named(ctx, TALL, name, &mut |ui| app.players_page(ui, 0))
}

/// Where a player's check stands: whether Players is open, its tab, the ID, and the maps they came from and went to.
fn at(app: &App) -> (bool, usize, String, Vec<String>, Option<String>, Option<String>) {
    let state = &app.players.investigation;
    (
        app.page == Page::Players,
        app.tab,
        state.eos_id_input.clone(),
        state.known_names.clone(),
        state.source_endpoint.clone(),
        state.destination_endpoint.clone(),
    )
}

#[test]
fn every_way_in_on_this_pc_reaches_the_same_check_or_the_backups() {
    let names = || vec!["Bobbie".to_owned(), "Rex".to_owned()];
    // The search: from the row, and from the player's details. The map seen last comes first.
    for from_details in [false, true] {
        let ctx = egui::Context::default();
        let (mut app, first, last) = local(&ctx);
        (app.page, app.tab) = (Page::Players, SEARCH);
        players(&ctx, &mut app);
        if from_details {
            press(&ctx, &mut app, "Details of Bobbie (Rex)");
        }
        press(&ctx, &mut app, PICK);
        assert_eq!(
            at(&app),
            (true, CHECK, EOS_ID.into(), names(), Some(last), Some(first)),
            "{from_details}"
        );
        assert!(
            app.players.investigation.pending.is_none(),
            "a check reads many files, so it is asked for"
        );
    }
    // A player's own menu knows one map.
    let ctx = egui::Context::default();
    let (mut app, first, _) = local(&ctx);
    click_named(&ctx, TALL, PLAYER_MENU, &mut |ui| app.player_menu(ui, 0, EOS_ID, "Bobbie"));
    assert_eq!(
        at(&app),
        (true, CHECK, EOS_ID.into(), vec!["Bobbie".into()], Some(first.clone()), None)
    );
    // The same menu and the details also search one server's backups at once.
    let searches = |app: &App, server: &str, words: &str| matches!(&app.dialog, Some(Dialog::FindPlayer { endpoint, term, search_now: true, .. }) if endpoint == server && term == words);
    click_named(&ctx, TALL, "Find in backups...", &mut |ui| app.player_menu(ui, 0, EOS_ID, "Bobbie"));
    assert!(searches(&app, &first, EOS_ID));
    app.dialog = None;
    (app.page, app.tab) = (Page::Players, SEARCH);
    players(&ctx, &mut app);
    press(&ctx, &mut app, "Details of Bobbie (Rex)");
    press(&ctx, &mut app, "Find in backups...");
    let last = app.engine.config().servers[1].endpoint.clone();
    assert!(searches(&app, &last, EOS_ID));
}

#[test]
fn a_local_check_is_given_exactly_what_was_picked_and_typed() {
    let ctx = egui::Context::default();
    let (mut app, first, last) = local(&ctx);
    app.start_survivor_investigation(EOS_ID, vec!["Bobbie".into()], Some(last.clone()), Some(first.clone()));
    app.players.investigation.incident_time_input = "2026-12-21 14:02".into();
    press(&ctx, &mut app, RUN);
    let request = app.players.investigation.scanned.clone().expect("a check was started");
    assert_eq!(request.eos_id, EOS_ID);
    assert_eq!(request.known_names, ["Bobbie"]);
    assert_eq!(
        (request.source_endpoint, request.destination_endpoint),
        (Some(last.clone()), Some(first.clone()))
    );
    assert_eq!(
        request.incident_time,
        Some(parse_incident_time("2026-12-21 14:02").unwrap().unwrap())
    );
    assert_eq!(
        request.profiles.iter().map(|p| p.endpoint.clone()).collect::<Vec<_>>(),
        [first, last]
    );
    let claims = backup_claims(&app.engine.config().servers, &app.engine.live());
    assert!(request.backup_claims == claims);
}

fn host(ops: &[&str]) -> (App, mpsc::Receiver<Command>) {
    let (mut app, commands) = crate::ui::client::live_host(ops, json!({}));
    (app.page, app.view) = (Page::Players, View::Server(0));
    app.tab = CHECK;
    app.sync_player_ops_scope();
    (app, commands)
}

fn asked(commands: &mpsc::Receiver<Command>) -> Vec<(String, &'static str, String, Value)> {
    commands
        .try_iter()
        .filter_map(|c| match c {
            Command::Preview {
                key,
                operation,
                path,
                body,
            } => Some((key, operation, path, body)),
            _ => None,
        })
        .collect()
}

const ALL: [&str; 7] = [
    "playerHistory",
    "players",
    "survivorInvestigate",
    "survivorRecovery",
    "backupRestore",
    "backups",
    "jobs",
];

#[test]
fn a_host_is_asked_for_exactly_what_was_picked_and_typed() {
    let ctx = egui::Context::default();
    let (mut app, commands) = host(&ALL);
    let utc = Local
        .from_local_datetime(&parse_incident_time("2026-12-21 14:02").unwrap().unwrap())
        .earliest()
        .unwrap()
        .to_utc()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    for (source, destination, time, scope, body) in [
        (
            Some("two"),
            Some("one"),
            "2026-12-21 14:02",
            InvestigationScope::ClusterOrAll,
            json!({"eosId": EOS_ID, "scope": "cluster", "sourceProfileId": "two", "destinationProfileId": "one", "anchorProfileId": "one", "incidentTimeUtc": utc}),
        ),
        (
            None,
            None,
            "",
            InvestigationScope::AllLocalServers,
            json!({"eosId": EOS_ID, "scope": "all", "anchorProfileId": "one"}),
        ),
    ] {
        app.start_survivor_investigation(EOS_ID, vec!["Bobbie".into()], source.map(Into::into), destination.map(Into::into));
        app.players.investigation.incident_time_input = time.into();
        app.players.investigation.scope = scope;
        press(&ctx, &mut app, RUN);
        let sent = asked(&commands);
        assert_eq!(sent.len(), 1);
        assert_eq!(
            (sent[0].1, sent[0].2.as_str()),
            ("survivorInvestigate", "/api/host/1/players/investigate")
        );
        assert_eq!(sent[0].3, body);
        app.client_cancel_survivor_investigation();
        app.players.investigation.cancel_in_flight();
    }
}

/// What a host answers for a player it can restore on "two", which is stopped.
pub(in crate::ui) fn ready_report() -> Value {
    json!({
        "eosId": EOS_ID, "accountNames": ["Bobbie"], "survivorNames": ["Rex"], "scannedAtUtc": "2026-12-21T15:00:00Z",
        "timedOut": false, "profilesChecked": 2, "saveRootsChecked": 2, "clusterRootsChecked": 1, "backupRootsChecked": 2,
        "archivesInspected": 1, "unreadableArchives": 0, "truncated": false, "tribeFilesSeen": 0,
        "liveProfiles": [], "transferClues": [],
        "candidates": [{
            "profileId": "two", "serverName": "Ragnarok", "map": "Ragnarok_WP", "clusterId": "alpha",
            "source": "world_backup", "archiveName": "Ragnarok_WP_21.12.2026_14.02.00.zip",
            "entryName": format!("{EOS_ID}.arkprofile"), "entrySizeBytes": 48_211, "archiveSizeBytes": 90_300_100,
            "profileCrc32": "01020304", "recoveryRevision": "a".repeat(64), "timestampUtc": "2026-12-21T14:02:00Z",
            "manual": false, "relevance": "expected_source", "selectionReason": "Matches expected source map",
            "elapsedText": "1h ago", "progressNote": "Progress saved after this may be absent."
        }],
        "uncertainLeads": [], "timeline": [], "issues": [], "readiness": {"blocked": false, "blockers": []}
    })
}

#[test]
fn a_review_on_the_host_names_the_same_backup_file_and_revision() {
    let ctx = egui::Context::default();
    let (mut app, commands) = host(&ALL);
    app.start_survivor_investigation(EOS_ID, vec!["Bobbie".into()], Some("two".into()), None);
    press(&ctx, &mut app, RUN);
    let key = asked(&commands).remove(0).0;
    lock(&app.client.as_ref().unwrap().session.view).reads.insert(
        key,
        Fetched {
            at: Instant::now(),
            result: Ok(ready_report()),
        },
    );
    players(&ctx, &mut app);
    press(&ctx, &mut app, REVIEW_ON_HOST);
    let sent = asked(&commands);
    assert_eq!(sent.len(), 1, "one review, and nothing that writes");
    assert_eq!(
        (sent[0].1, sent[0].2.as_str()),
        ("backupRestore", "/api/host/1/profiles/two/backups/restore/preview")
    );
    assert_eq!(
        sent[0].3,
        json!({"backupFileName": "Ragnarok_WP_21.12.2026_14.02.00.zip", "scope": "survivor",
            "file": format!("{EOS_ID}.arkprofile"), "recoveryRevision": "a".repeat(64)})
    );
}

#[test]
fn every_way_in_on_a_host_reaches_the_same_check() {
    let ctx = egui::Context::default();
    let (mut app, _commands) = host(&ALL);
    click_named(&ctx, TALL, PLAYER_MENU, &mut |ui| app.player_menu(ui, 1, EOS_ID, "Bobbie"));
    assert_eq!(
        at(&app),
        (true, CHECK, EOS_ID.into(), vec!["Bobbie".into()], Some("two".into()), None)
    );
}
