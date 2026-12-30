//! What the shared pages ask a host for beyond a single click: its game INI files, its player lists, moving,
//! copying and removing servers, cancelling countdowns and jobs, cleaning mods and restoring any part of a
//! backup. Each request names the host and goes over the routes it advertises; nothing here reads or writes
//! this PC's game files.

use super::*;
use crate::backup::KeptFor;
use crate::config::HistoryEntry;
use crate::ui::backups::{backup_mark, kept_label};
use dialogs::Dialog;

mod archive_test;
mod download;

// Older hosts omit the object and enforce their own broad permissions.
// Once advertised, a missing or malformed grant must not enable an action.
fn backup_granted(body: &serde_json::Value, action: &str) -> bool {
    body.get("backupGrants").is_none_or(|grants| grants[action] == true)
}

/// What a backup restore can put back, as the host's restore preview takes it, with the words for each.
pub(in crate::ui) const RESTORE_SCOPES: [(&str, &str); 11] = [
    ("world", "The world"),
    ("everything", "Everything in the backup"),
    ("players", "Player and tribe files"),
    ("profiles", "Player profiles"),
    ("tribes", "Tribes"),
    ("tributes", "Tribute uploads"),
    ("settings", "Game.ini and GameUserSettings.ini"),
    ("cluster", "Cluster transfers"),
    ("mod_data", "Mod save data"),
    ("server_setup", "This server's settings in the app"),
    ("one", "One file"),
];

/// A request the pages build in full: what it does in words, the capability it needs, and its path and body.
/// With a preview it is asked about first, and the host's preview names what it would do.
#[derive(Clone, Debug, PartialEq)]
pub(in crate::ui) struct Built {
    pub(in crate::ui) operation: &'static str,
    /// What the person did, naming the server; the host's name is added after it.
    pub(in crate::ui) what: String,
    /// Where it is sent, or for one with a preview where it is carried out.
    pub(in crate::ui) path: String,
    pub(in crate::ui) body: Value,
    /// The preview's path and body.
    pub(in crate::ui) preview: Option<(String, Value)>,
    /// The verb on the button that confirms it, before the host's name.
    pub(in crate::ui) verb: &'static str,
    pub(in crate::ui) survivor: Option<Box<super::survivor::Review>>,
}

fn profile_path(profile: &str, rest: &str) -> String {
    format!("/api/host/1/profiles/{}/{rest}", segment(profile))
}

impl Built {
    pub(in crate::ui) fn start_empty_once(profile: &str, server: &str, revision: &str) -> Self {
        Self::new(
            "emptyStartOnce",
            format!("Start {server} once without active mods"),
            profile_path(profile, "start"),
            json!({"emptyStartRevision": revision}),
        )
    }

    fn new(operation: &'static str, what: String, path: String, body: Value) -> Self {
        Self {
            operation,
            what,
            path,
            body,
            preview: None,
            verb: "Go ahead",
            survivor: None,
        }
    }

    /// Asked about first: the preview at `base/preview` with `body`, then carried out at `base/execute`.
    fn planned(operation: &'static str, what: String, base: String, body: Value, verb: &'static str) -> Self {
        Self {
            operation,
            what,
            path: format!("{base}/execute"),
            body: json!({}),
            preview: Some((format!("{base}/preview"), body)),
            verb,
            survivor: None,
        }
    }

    pub(in crate::ui) fn act(self) -> Act {
        Act::Built(Box::new(self))
    }

    pub(in crate::ui) fn bans(profile: &str, server: &str, add: &[String], remove: &[String]) -> Self {
        let what = match (add, remove) {
            ([one], []) => format!("Ban {one} on {server}"),
            ([], [one]) => format!("Unban {one} on {server}"),
            _ => format!("Change the ban list of {server}"),
        };
        Self::new("bansEdit", what, profile_path(profile, "bans"), id_lists(add, remove))
    }

    pub(in crate::ui) fn whitelist(profile: &str, server: &str, add: &[String], remove: &[String]) -> Self {
        let what = match (add, remove) {
            ([one], []) => format!("Add {one} to the whitelist of {server}"),
            ([], [one]) => format!("Take {one} off the whitelist of {server}"),
            _ => format!("Change the whitelist of {server}"),
        };
        Self::new(
            "playerWhitelistEdit",
            what,
            profile_path(profile, "players/whitelist"),
            id_lists(add, remove),
        )
    }

    /// `set` replaces the list; otherwise `add` and `remove` change it. Admin lists are a settings group, so
    /// the edit names the revision it began from.
    pub(in crate::ui) fn admins(profile: &str, server: &str, change: AdminChange, base_revision: &str) -> Self {
        let (what, mut body) = match change {
            AdminChange::Grant(id) => (format!("Make {id} an admin on {server}"), json!({"add": [id]})),
            AdminChange::Revoke(id) => (format!("Take admin from {id} on {server}"), json!({"remove": [id]})),
            AdminChange::Add(ids) => (format!("Add {} on {server}", plural(ids.len(), "admin")), json!({"add": ids})),
            AdminChange::Set(ids) => (format!("Copy the admin list to {server}"), json!({"set": ids})),
        };
        body["manageAdmins"] = json!(true);
        body["baseRevision"] = json!(base_revision);
        Self::new("adminsEdit", what, profile_path(profile, "admins"), body)
    }

    /// The whole list wanted, replacing what the host has: the host works out who to add and take off.
    pub(in crate::ui) fn list_set(profile: &str, server: &str, bans: bool, ids: &[String]) -> Self {
        let (operation, what, rest) = if bans {
            ("bansEdit", format!("Replace the ban list of {server}"), "bans")
        } else {
            (
                "playerWhitelistEdit",
                format!("Replace the whitelist of {server}"),
                "players/whitelist",
            )
        };
        Self::new(operation, what, profile_path(profile, rest), json!({"set": ids}))
    }

    pub(in crate::ui) fn cancel_update(profile: &str, server: &str) -> Self {
        Self::new(
            "cancelUpdate",
            format!("Cancel the update of {server}"),
            profile_path(profile, "update/cancel"),
            json!({}),
        )
    }

    pub(in crate::ui) fn cancel_queued(profile: &str, server: &str) -> Self {
        Self::new(
            "cancelQueued",
            format!("Take {server} out of the waiting line"),
            profile_path(profile, "queue/cancel"),
            json!({}),
        )
    }

    fn cancel_backup(profile: &str, server: &str) -> Self {
        Self::new(
            "backupCancel",
            format!("Cancel the waiting backup of {server}"),
            profile_path(profile, "backups/cancel"),
            json!({}),
        )
    }

    pub(in crate::ui) fn keep_world(profile: &str, server: &str) -> Self {
        let what = format!("Keep the new world of {server}");
        let path = profile_path(profile, "backups/keep-world");
        Self::planned("backupKeepWorld", what, path, json!({}), "Keep the new world")
    }

    /// `kind` is `all`, `starts`, `updates`, `restarts` or `countdowns`.
    pub(in crate::ui) fn cancel_queue(kind: &str, what: &str) -> Self {
        Self::new(
            "cancelQueue",
            what.to_owned(),
            "/api/host/1/queue/cancel".into(),
            json!({"kind": kind}),
        )
    }

    pub(in crate::ui) fn live_refresh(profile: &str, server: &str) -> Self {
        Self::new(
            "liveRefresh",
            format!("Ask {server} to read its live settings again"),
            profile_path(profile, "live/refresh"),
            json!({}),
        )
    }

    pub(in crate::ui) fn switch_to_public(profile: &str, server: &str) -> Self {
        Self::new(
            "switchToPublic",
            format!("Switch {server} to the stable game build"),
            profile_path(profile, "branch/public"),
            json!({}),
        )
    }

    pub(in crate::ui) fn steamcmd_setup() -> Self {
        Self::new(
            "steamcmdSetup",
            "Set up SteamCMD".into(),
            "/api/host/1/steamcmd/setup".into(),
            json!({}),
        )
    }

    pub(in crate::ui) fn bot_commands(remove: bool) -> Self {
        let (what, action) = if remove {
            ("Remove the bot's slash commands", "remove")
        } else {
            ("Register the bot's slash commands again", "update")
        };
        Self::new(
            "botCommands",
            what.into(),
            "/api/host/1/bot/commands".into(),
            json!({"action": action}),
        )
    }

    pub(in crate::ui) fn link_test(name: &str) -> Self {
        Self::new(
            "linkTest",
            format!("Test the link {name}"),
            "/api/host/1/settings/links/test".into(),
            json!({"name": name}),
        )
    }

    pub(in crate::ui) fn backup_folder(profile: &str, server: &str, folder: &str) -> Self {
        let destination = if folder.is_empty() { "the default save folder" } else { folder };
        let what = format!("Move the backups of {server} to {destination}");
        Self::planned(
            "backupFolderMove",
            what,
            profile_path(profile, "backups/folder"),
            json!({"folder": folder}),
            "Move",
        )
    }

    pub(in crate::ui) fn settings_backup(profile: &str, server: &str) -> Self {
        Self::new(
            "settingsBackupCreate",
            format!("Back up the settings files of {server}"),
            profile_path(profile, "backups/settings/create"),
            json!({}),
        )
    }

    /// Restoring or deleting one player profile backup (`player`) or settings backup, asked about first.
    pub(in crate::ui) fn side_backup(profile: &str, server: &str, player: bool, restore: bool, file: &str) -> Self {
        let (operation, kind) = match (player, restore) {
            (true, true) => ("playerBackupRestore", "players"),
            (true, false) => ("playerBackupDelete", "players"),
            (false, true) => ("settingsBackupRestore", "settings"),
            (false, false) => ("settingsBackupDelete", "settings"),
        };
        let (what, verb, action) = if restore {
            (format!("Restore {file} on {server}"), "Restore", "restore")
        } else {
            (format!("Delete the backup {file} of {server}"), "Delete", "delete")
        };
        let base = profile_path(profile, &format!("backups/{kind}/{action}"));
        Self::planned(operation, what, base, json!({"fileName": file}), verb)
    }

    pub(in crate::ui) fn profile_create(name: &str, folder: &str, map: &str) -> Self {
        Self::new(
            "profileCreate",
            format!("Create {name} in {folder}"),
            "/api/host/1/profiles/create".into(),
            json!({"name": name, "folder": folder, "map": map}),
        )
    }

    /// Force stops every server, or those of `cluster`, after the host's preview names them.
    pub(in crate::ui) fn kill_all(cluster: Option<&str>) -> Self {
        let (what, body) = match cluster {
            Some(cluster) => (format!("Force stop cluster {cluster}"), json!({"cluster": cluster})),
            None => ("Force stop every server".to_owned(), json!({})),
        };
        Self::planned("bulkKillAll", what, "/api/host/1/bulk/kill-all".into(), body, "Force stop")
    }

    pub(in crate::ui) fn cancel_job(job: &str, what: String) -> Self {
        Self::new("cancelJob", what, format!("/api/host/1/jobs/{}/cancel", segment(job)), json!({}))
    }

    pub(in crate::ui) fn cancel_countdown(profile: &str, server: &str) -> Self {
        Self::new(
            "cancelCountdown",
            format!("Cancel the countdown of {server}"),
            profile_path(profile, "countdown/cancel"),
            json!({}),
        )
    }

    pub(in crate::ui) fn mod_clean(profile: &str, server: &str) -> Self {
        let what = format!("Clean up the mods folder of {server}");
        Self::planned("modClean", what, profile_path(profile, "mods/clean"), json!({}), "Clean up")
    }

    pub(in crate::ui) fn mod_reset(profile: &str, server: &str) -> Self {
        let what = format!("Download every mod of {server} again");
        Self::planned("modReset", what, profile_path(profile, "mods/reset"), json!({}), "Download again")
    }

    pub(in crate::ui) fn mod_delete_cache(profile: &str, server: &str) -> Self {
        let what = format!("Delete the cached mod files of {server}");
        Self::planned(
            "modDeleteCache",
            what,
            profile_path(profile, "mods/delete-cache"),
            json!({}),
            "Delete",
        )
    }

    pub(in crate::ui) fn mods_add(profile: &str, server: &str, ids: &[u64]) -> Self {
        Self::new(
            "modAdd",
            format!("Add {} to {server}", plural(ids.len(), "mod")),
            profile_path(profile, "mods/add"),
            json!({"mods": ids}),
        )
    }

    pub(in crate::ui) fn mods_remove(profile: &str, server: &str, id: u64, name: &str) -> Self {
        Self::new(
            "modRemove",
            format!("Remove {name} from {server}"),
            profile_path(profile, "mods/remove"),
            json!({"mods": [id]}),
        )
    }

    pub(in crate::ui) fn mods_remove_all(profile: &str, server: &str) -> Self {
        Self::new(
            "modRemove",
            format!("Remove every mod from {server}"),
            profile_path(profile, "mods/remove"),
            json!({"all": true}),
        )
    }

    pub(in crate::ui) fn mods_sync(profile: &str, server: &str, targets: &[String], replace: bool) -> Self {
        Self::new(
            "modUpdate",
            format!("Copy the mods of {server} to {}", plural(targets.len(), "server")),
            profile_path(profile, "mods/update"),
            json!({"syncTargets": targets, "replace": replace}),
        )
    }

    pub(in crate::ui) fn mods_copy(
        profile: &str,
        server: &str,
        target: &str,
        target_name: &str,
        options: crate::mods::ModCopyOptions,
        revision: &str,
    ) -> Self {
        let what = if options.replace {
            format!("Replace the mods of {target_name} with those of {server}")
        } else {
            format!("Copy the mods of {server} to {target_name}")
        };
        Self::new(
            "modCopy",
            what,
            profile_path(profile, "mods/copy"),
            json!({
                "targetProfileId": target,
                "copyRevision": revision,
                "replace": options.replace,
                "includePassive": options.include_passive,
                "includeDisabled": options.include_disabled,
                "includeDev": options.include_dev,
            }),
        )
    }

    pub(in crate::ui) fn mods_import(profile: &str, server: &str, folder: &str, copy_files: bool) -> Self {
        Self::new(
            "modImport",
            format!("Add the mods in {folder} to {server}"),
            profile_path(profile, "mods/import"),
            json!({"folder": folder, "copyFiles": copy_files, "replace": false}),
        )
    }

    pub(in crate::ui) fn copy(profile: &str, server: &str, name: &str, folder: &str, with_files: bool) -> Self {
        Self::new(
            "profileCopy",
            format!("Copy {server} as {name}"),
            profile_path(profile, "copy"),
            json!({"name": name, "folder": folder, "withFiles": with_files}),
        )
    }

    pub(in crate::ui) fn settings_copy(profile: &str, server: &str, target: &str, target_name: &str) -> Self {
        Self::new(
            "settingsCopy",
            format!("Copy the settings of {server} to {target_name}"),
            profile_path(profile, "settings-copy"),
            json!({"targetProfileId": target}),
        )
    }

    pub(in crate::ui) fn folder(profile: &str, server: &str, folder: &str) -> Self {
        Self::new(
            "profileFolder",
            format!("Set the install folder of {server} to {folder}"),
            profile_path(profile, "folder"),
            json!({"folder": folder}),
        )
    }

    pub(in crate::ui) fn move_folder(profile: &str, server: &str, folder: &str) -> Self {
        let what = format!("Move {server} to {folder}");
        Self::planned(
            "profileMove",
            what,
            profile_path(profile, "move"),
            json!({"folder": folder}),
            "Move",
        )
    }

    pub(in crate::ui) fn remove(profile: &str, server: &str, delete_files: bool) -> Self {
        let what = if delete_files {
            format!("Remove {server} and delete its files")
        } else {
            format!("Remove {server} from the app")
        };
        Self::planned(
            "profileRemove",
            what,
            profile_path(profile, "remove"),
            json!({"deleteFiles": delete_files}),
            "Remove",
        )
    }

    /// `scope` is one of `RESTORE_SCOPES`; `one` names the file for the scope `one`.
    pub(in crate::ui) fn restore(profile: &str, server: &str, backup: &str, scope: &str, one: Option<&str>) -> Self {
        let mut body = json!({"backupFileName": backup, "scope": scope});
        if let Some(file) = one {
            body["file"] = json!(file);
        }
        let what = match one {
            Some(file) => format!("Restore {file} from {backup} to {server}"),
            None => format!("Restore {backup} to {server}"),
        };
        Self::planned("backupRestore", what, profile_path(profile, "backups/restore"), body, "Restore")
    }

    pub(in crate::ui) fn undo_restore(profile: &str, server: &str) -> Self {
        let what = format!("Undo the last restore of {server}");
        Self::planned(
            "backupUndoRestore",
            what,
            profile_path(profile, "backups/undo-restore"),
            json!({}),
            "Undo restore",
        )
    }
}

/// An admin list change, as the Players page asks for one.
pub(in crate::ui) enum AdminChange {
    Grant(String),
    Revoke(String),
    Add(Vec<String>),
    Set(Vec<String>),
}

fn id_lists(add: &[String], remove: &[String]) -> Value {
    let mut body = json!({});
    if !add.is_empty() {
        body["add"] = json!(add);
    }
    if !remove.is_empty() {
        body["remove"] = json!(remove);
    }
    body
}

/// A question about a host the pages ask in a window of their own.
pub(in crate::ui) enum Ask {
    Copy {
        id: String,
        name: String,
        folder: String,
        with_files: bool,
        browse: bool,
    },
    Move {
        id: String,
        folder: String,
        browse: bool,
    },
    Folder {
        id: String,
        folder: String,
        browse: bool,
    },
    Remove {
        id: String,
        delete_files: bool,
    },
    CopySettings {
        id: String,
        to: Vec<String>,
    },
    CopyMods {
        id: String,
        to: Option<String>,
        confirm_replace: Option<String>,
        options: crate::mods::ModCopyOptions,
    },
    Restore {
        id: String,
        backup: String,
        scope: usize,
        one: String,
    },
    ModImport {
        id: String,
        folder: String,
        copy_files: bool,
        browse: bool,
    },
}

impl Ask {
    fn id(&self) -> &str {
        match self {
            Ask::Copy { id, .. }
            | Ask::Move { id, .. }
            | Ask::Folder { id, .. }
            | Ask::Remove { id, .. }
            | Ask::CopySettings { id, .. }
            | Ask::CopyMods { id, .. }
            | Ask::Restore { id, .. }
            | Ask::ModImport { id, .. } => id,
        }
    }
}

/// A cached row of a host's backup list, parsed once per fetched snapshot.
#[derive(Clone)]
struct BackupRow {
    when: String,
    /// Made by hand, or why the backup limits leave it alone.
    label: Option<(&'static str, Color32)>,
    file: String,
    size: String,
    testable: bool,
}

/// On narrow host grids, keep the date and filename ahead of the decorative arrow.
fn host_restore_button(ui: &mut Ui, reason: Option<&str>, roomy: bool) -> bool {
    let button = if roomy {
        icon_button_if(ui, reason.is_none(), icon::BACKUP_RESTORE, "Restore...", Look::Plain)
    } else {
        ui.add_enabled(reason.is_none(), styled("Restore...", Look::Plain))
    };
    explained(button, reason).clicked()
}

/// The button beside Restore... in a list of a host's backups.
#[derive(Clone, Copy)]
enum Second {
    Delete,
    Test,
}

/// Reserve space for the size and actions before a long filename can push them off the grid.
fn host_backup_columns(width: f32, second: Option<Second>) -> (bool, f32, f32) {
    let roomy = width >= if second.is_some() { 740.0 } else { 640.0 };
    let gap = if roomy { 18.0 } else { 8.0 };
    let restore = if roomy { 118.0 } else { 94.0 };
    // Include the horizontal spacing between Restore... and Delete... inside column 4.
    let second = second.map_or(0.0, |second| match second {
        Second::Delete => 114.0,
        Second::Test => 56.0 + gap,
    });
    let room = width - 80.0 - restore - second - 3.0 * gap;
    (roomy, gap, room)
}

/// The widths of a backup's time and name.
fn host_backup_widths(room: f32) -> [f32; 2] {
    // The time tells backups apart, so in a small window the name gives way first, down to the room "Manual" needs.
    let date = (room - 58.0).clamp(48.0, (room * 0.45).clamp(168.0, 184.0));
    [date, (room - date).max(48.0)]
}

/// The room a name needs beside why its backup is kept. With less, that goes on a line of its own.
const KEPT_ROOM: f32 = 270.0;
const KEPT_LINE: f32 = 24.0;

/// One line per cell for fixed-height virtualization, or two with the `label` `below`. Truncated labels reveal their full
/// text on hover.
fn host_backup_labels(ui: &mut Ui, room: f32, date: &str, name: &str, label: Option<(&str, Color32)>, below: bool) {
    let [date_width, name_width] = host_backup_widths(room);
    if let Some((words, colour)) = label.filter(|_| below) {
        for (text, width) in [(date, date_width), (name, name_width)] {
            let (cell, _) = ui.allocate_exact_size(egui::vec2(width, BUTTON_HEIGHT + KEPT_LINE), egui::Sense::hover());
            let line = |top: f32, size: egui::Vec2| {
                egui::UiBuilder::new()
                    .max_rect(egui::Rect::from_min_size(cell.min + egui::vec2(0.0, top), size))
                    .layout(egui::Layout::left_to_right(egui::Align::Center))
            };
            ui.new_child(line(0.0, egui::vec2(width, BUTTON_HEIGHT)))
                .add(egui::Label::new(text).truncate());
            if text == date {
                backup_mark(
                    &mut ui.new_child(line(BUTTON_HEIGHT - 2.0, egui::vec2(room, 22.0))),
                    (words, colour),
                );
            }
        }
        return;
    }
    for (text, width, label) in [(date, date_width, None), (name, name_width, label)] {
        ui.allocate_ui_with_layout(
            egui::vec2(width, BUTTON_HEIGHT),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                if let Some(label) = label {
                    backup_mark(ui, label);
                }
                ui.add(egui::Label::new(text).truncate());
            },
        );
    }
}

/// When a backup was made. A time that can't be read is shown as the host sent it.
fn backup_time(backup: &Value) -> String {
    local_time(&backup["utc"]).unwrap_or_else(|| backup["utc"].as_str().unwrap_or_default().to_owned())
}

/// The pages' own state on a host's screens.
#[derive(Default)]
pub(in crate::ui) struct PagesState {
    pub(in crate::ui) ask: Option<Ask>,
    /// The words searched for in the host's backups, and the key its answer is kept under.
    search: String,
    /// The words came from another page, so they are looked for as soon as this one shows.
    search_now: bool,
    searched: Option<String>,
    searches: u64,
    archive_test: Option<archive_test::Test>,
    archive_history: archive_test::History,
    download: download::Panel,
    /// Cached parsed backup rows keyed by `(profile_id, Fetched::at)`.
    backups_cache: Option<(String, Instant, std::sync::Arc<[BackupRow]>)>,
}

fn ini_preview(ui: &mut Ui, content: &str) {
    let end = content.floor_char_boundary(16 * 1024);
    egui::ScrollArea::both().max_height(250.).max_width(460.).show(ui, |ui| {
        ui.monospace(&content[..end]);
    });
    if end < content.len() {
        ui.label("Showing the first 16 KiB.");
    }
}

/// One of a server's game INI files as the host serves it.
pub(in crate::ui) struct HostIni {
    pub(in crate::ui) name: &'static str,
    pub(in crate::ui) revision: String,
    pub(in crate::ui) content: String,
    pub(in crate::ui) waiting: bool,
}

/// The dialogs a host's screens answer here rather than in `client_dialog`.
pub(super) fn answers(dialog: &Dialog) -> bool {
    matches!(
        dialog,
        Dialog::ConfirmBan { .. }
            | Dialog::ConfirmUnban { .. }
            | Dialog::ConfirmAdmin { .. }
            | Dialog::ImportAdmins { .. }
            | Dialog::CopyList { .. }
            | Dialog::CopyToAll { what: "Admin list", .. }
            | Dialog::ResetPage { .. }
            | Dialog::ConfirmPreset { .. }
            | Dialog::CleanMods(_)
            | Dialog::ResetMods { .. }
            | Dialog::RemoveMods(_)
            | Dialog::UndoRestore { .. }
            | Dialog::ImportMods { .. }
            | Dialog::CopyMods { .. }
            | Dialog::RemoveMod { .. }
    )
}

/// One INI file marked as changed on the host while it was edited here: who changed it, which keys differ
/// between their text and this window's, and Keep mine or Use theirs. True when the draft was dropped.
pub(super) fn ini_conflict(
    ui: &mut Ui,
    view: &mut remote_host::View,
    id: &str,
    draft: &remote_host::Draft,
    theirs: &remote_host::Theirs,
    host: &str,
    send: &mut Vec<Command>,
) -> bool {
    let file = draft.field.as_str();
    ui.label(RichText::new(format!("{file} was changed on {host} by {} since you began.", theirs.by)).color(BAD));
    let (current, mine) = (theirs.value.as_str().unwrap_or_default(), draft.value.as_str().unwrap_or_default());
    match remote_host::ini_key_edits(current, mine) {
        Some(edits) => {
            for edit in edits.iter().take(6) {
                let theirs = edit.base.as_deref().unwrap_or("Game default");
                let yours = edit.value.as_deref().unwrap_or("taken out");
                ui.label(format!("{} {}: theirs {theirs}, yours {yours}", edit.section, edit.key));
            }
            if edits.len() > 6 {
                ui.label(RichText::new(format!("and {} more", edits.len() - 6)).color(MUTED));
            }
        }
        None => drop(ui.label(RichText::new("The two texts differ by more than single settings.").color(MUTED))),
    }
    let mut dropped = false;
    ui.horizontal(|ui| {
        if ui
            .add(styled("Keep mine", Look::Plain))
            .on_hover_text("Puts your changes on their text. The next save sends them.")
            .clicked()
        {
            view.keep_mine_ini(id, file);
            send.push(Command::PersistDrafts);
        }
        if ui.add(styled("Use theirs", Look::Plain)).clicked() {
            view.use_theirs(id, file);
            view.saves.remove(id);
            view.generation += 1;
            send.push(Command::PersistDrafts);
            send.push(Command::Read {
                key: remote_host::ini_key(id),
                operation: "iniRead",
                path: profile_path(id, "ini"),
            });
            dropped = true;
        }
    });
    dropped
}

fn show_mod_copy_preview(ui: &mut Ui, preview: &crate::mods::ModCopyPreview) {
    ui.add_space(4.0);
    ui.label(
        RichText::new(format!(
            "{} to add, {} kept, {} to remove, {} skipped",
            preview.added.len(),
            preview.kept.len(),
            preview.removed.len(),
            preview.skipped.len()
        ))
        .color(if preview.removed.is_empty() { MUTED } else { WARN }),
    );
    if preview.would_change && preview.added.is_empty() && preview.removed.is_empty() {
        ui.label("The mod order, flags or names will change.");
    }
    egui::ScrollArea::vertical()
        .id_salt("remote-mod-copy")
        .max_height(140.0)
        .show(ui, |ui| {
            for (label, items) in [
                ("Remove", &preview.removed),
                ("Add", &preview.added),
                ("Keep", &preview.kept),
                ("Skip", &preview.skipped),
            ] {
                for item in items {
                    let name = item.name.as_deref().unwrap_or("Mod");
                    let flags = [(item.passive, "passive"), (item.disabled, "off"), (item.dev, "dev")]
                        .into_iter()
                        .filter_map(|(set, flag)| set.then_some(flag))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let mut text = format!("{label}  {name} ({})", item.id);
                    if !flags.is_empty() {
                        text.push_str(&format!("  {flags}"));
                    }
                    ui.label(RichText::new(text).color(if label == "Remove" { WARN } else { MUTED }));
                }
            }
        });
}

/// A question with Cancel and the buttons after it. The pressed button's place, Some(0) for Cancel or a close.
fn question(ctx: &egui::Context, title: &str, add: impl FnOnce(&mut Ui), buttons: &[(&str, Look, Option<&str>)]) -> Option<usize> {
    let shown = modal(ctx, "host-page-question", |ui| {
        ui.set_width((ctx.content_rect().width() - 80.0).clamp(320.0, 520.0));
        let close = closable_title(ui, title);
        egui::ScrollArea::vertical()
            .id_salt(("host-page-question-body", title))
            .max_height((ctx.content_rect().height() - 180.0).max(120.0))
            .auto_shrink([false, true])
            .show(ui, add);
        let mut pressed = close.then_some(0);
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            if ui.add(styled("Cancel", Look::Plain)).clicked() {
                pressed = Some(0);
            }
            for (at, (label, look, why)) in buttons.iter().enumerate() {
                if explained(ui.add_enabled(why.is_none(), styled(label, *look)), *why).clicked() {
                    pressed = Some(at + 1);
                }
            }
        });
        pressed
    });
    if shown.inner.is_none() && shown.should_close() {
        return Some(0);
    }
    shown.inner
}

impl App {
    fn link(&self) -> Option<&ClientLink> {
        self.client.as_ref()
    }

    pub(in crate::ui) fn client_host(&self) -> String {
        self.link().map(ClientLink::host_name).unwrap_or_default()
    }

    /// A server's profile id and name by its place in the list.
    fn named(&self, index: usize) -> Option<(String, String)> {
        self.engine
            .config()
            .servers
            .get(index)
            .map(|s| (s.endpoint.clone(), s.name.clone()))
    }

    /// The place in the list of the server with profile id `id` now.
    fn index_of(&self, id: &str) -> Option<usize> {
        self.engine.config().servers.iter().position(|s| s.endpoint == id)
    }

    /// The server a question is about, by the id taken when it first showed: the host's list can change order
    /// while it is open. None when the server went from the host meanwhile.
    fn asked_about(&mut self, index: usize) -> Option<usize> {
        let first = self.named(index).map(|(id, _)| id);
        let link = self.client.as_mut()?;
        let id = link.question_about.get_or_insert_with(|| first.unwrap_or_default()).clone();
        self.index_of(&id)
    }

    /// Sends `built` for the server at `index`, asked about first when it has a preview.
    pub(in crate::ui) fn client_send(&mut self, index: Option<usize>, built: Built) -> bool {
        self.client_act(index, built.act())
    }

    /// Why `operation` can't be asked of the host now, or None.
    pub(in crate::ui) fn client_why(&self, operation: &str) -> Option<String> {
        self.link().and_then(|link| link.refusal(operation))
    }

    /// As `client_why`, for the server with profile id `id`, whose tool access may also keep it.
    pub(in crate::ui) fn client_why_for(&self, operation: &str, id: &str) -> Option<String> {
        self.link().and_then(|link| link.refusal_for(operation, id))
    }

    /// The admin list revision the host last served for a server, which an admin change begins from.
    fn admin_revision(&self, id: &str) -> String {
        self.link()
            .map(|link| {
                lock(&link.session.view).settings.get(id).map_or_else(String::new, |loaded| {
                    loaded["revisions"]["admin_lists"].as_str().unwrap_or_default().to_owned()
                })
            })
            .unwrap_or_default()
    }

    // -------------------------------------------------------------------------------------------------------
    // Game INI files

    /// The host's INI files for the server at `index`, read now and then while the page is open. None until
    /// the first answer.
    pub(in crate::ui) fn client_ini(&mut self, index: usize) -> Option<Result<Vec<HostIni>, String>> {
        let (id, _) = self.named(index)?;
        let link = self.client.as_mut()?;
        let key = remote_host::ini_key(&id);
        link.read_now_and_then(key.clone(), "iniRead", profile_path(&id, "ini"));
        let fetched = lock(&link.session.view).reads.get(&key).cloned()?;
        Some(fetched.result.and_then(|body| {
            if body.get("profileId").is_some_and(|profile| profile != &id) {
                return Err("The host returned INI files for a different server. Waiting for a fresh copy.".into());
            }
            crate::settings_file::FILES
                .iter()
                .filter(|&&name| body["files"][name]["unavailable"] != "waitingConflict")
                .map(|&name| {
                    let file = &body["files"][name];
                    let incomplete = || format!("The host returned incomplete data for {name}. Waiting for a fresh copy.");
                    let revision = file["revision"].as_str().filter(|r| !r.trim().is_empty()).ok_or_else(incomplete)?;
                    let content = file["content"].as_str().ok_or_else(incomplete)?;
                    Ok(HostIni {
                        name,
                        revision: revision.to_owned(),
                        content: content.to_owned(),
                        waiting: file["waitingForNextStart"] == true,
                    })
                })
                .collect()
        }))
    }

    pub(in crate::ui) fn host_ini_context(&mut self, ui: &mut Ui, id: &str, file: &HostIni) {
        let Some(link) = self.client.as_mut() else { return };
        let (status, failed, lossless, guarded) = {
            let view = lock(&link.session.view);
            (
                view.ini_storage(id, file.name),
                view.draft_read_failed,
                view.has_operation("iniLossless"),
                view.has_operation("iniGuardedQueue"),
            )
        };
        if let Some(status) = status {
            ui.label(status);
        }
        if failed {
            ui.colored_label(
                WARN,
                "Your unsaved changes from last time couldn't be read. Look at the drafts file on this PC before you close the Hub.",
            );
        }
        if !lossless {
            ui.label("This host has an older Hub. Saving here can change special letters or line endings in the file.");
        }
        if !guarded {
            ui.label("This host has an older Hub. An edit waiting for the next start can be overwritten there.");
        }
        ui.horizontal_wrapped(|ui| {
            if link.refusal("iniRead").is_none() {
                ui.menu_button("Next start", |ui| {
                    ui.label(if file.waiting {
                        "Includes the edits waiting on the host. Local drafts are excluded."
                    } else {
                        "Host file before launch options. Local drafts are excluded."
                    });
                    ini_preview(ui, &file.content);
                });
            }
            if let Some(why) = link.refusal("iniHistory") {
                ui.add_enabled(false, egui::Button::new("History")).on_disabled_hover_text(why);
                return;
            }
            ui.menu_button("History", |ui| {
                let file_id = if file.name == "Game.ini" { "game" } else { "gus" };
                let key = format!("ini-history:{id}:{file_id}");
                link.read_now_and_then(key.clone(), "iniHistory", profile_path(id, &format!("ini?history={file_id}")));
                let fetched = lock(&link.session.view).reads.get(&key).cloned();
                ui.label("Read-only preview of known numbers and switches");
                match fetched.as_ref().map(|f| &f.result) {
                    None => {
                        ui.spinner();
                    }
                    Some(Ok(body)) if body["profileId"] == id && body["name"] == file.name && body["revisions"].is_array() => {
                        if body["limited"] == true {
                            ui.colored_label(WARN, "Large revisions omitted.");
                        }
                        let revisions = body["revisions"].as_array().unwrap();
                        if revisions.is_empty() {
                            ui.label("No saved revisions to show.");
                        }
                        for (i, row) in revisions.iter().enumerate() {
                            ui.push_id(i, |ui| {
                                ui.collapsing(row["label"].as_str().unwrap_or("Earlier file"), |ui| {
                                    ini_preview(ui, row["content"].as_str().unwrap_or_default());
                                    if row["truncated"] == true {
                                        ui.label("Partial preview");
                                    }
                                })
                            });
                        }
                    }
                    Some(Err(why)) => {
                        ui.colored_label(WARN, why);
                    }
                    _ => {
                        ui.colored_label(WARN, "History unavailable. Reopen the file and try again.");
                    }
                }
            });
        });
    }

    pub(in crate::ui) fn client_ini_matches(&self, id: &str, file: &HostIni, text: &str) -> bool {
        self.link()
            .and_then(|link| {
                lock(&link.session.view)
                    .ini_draft(id, file.name)
                    .and_then(|d| d.value.as_str().map(|v| v == text))
            })
            .unwrap_or_else(|| file.content == text)
    }

    /// The text of `file` as this window shows it: its draft when it has one, else the host's.
    pub(in crate::ui) fn client_ini_text(&self, id: &str, file: &HostIni) -> String {
        self.link()
            .and_then(|link| {
                lock(&link.session.view)
                    .ini_draft(id, file.name)
                    .and_then(|d| d.value.as_str().map(str::to_owned))
            })
            .unwrap_or_else(|| file.content.clone())
    }

    /// Keeps `text` as the draft of `file` for the server with profile id `id`, or drops the draft when it is
    /// the host's text again. Drafts containing credentials stay in memory.
    pub(in crate::ui) fn client_ini_edited(&mut self, id: &str, file: &HostIni, text: &str) {
        let Some(link) = self.client.as_ref() else { return };
        let changed = {
            let mut view = lock(&link.session.view);
            let before = view.ini_draft(id, file.name).map(|d| d.value.clone());
            // A draft keeps the base it began from, so a newer host text doesn't move it.
            let (revision, base) = view
                .ini_draft(id, file.name)
                .map(|d| (d.base_revision.clone(), d.base.as_str().unwrap_or_default().to_owned()))
                .unwrap_or_else(|| (file.revision.clone(), file.content.clone()));
            view.set_ini_draft(id, file.name, &revision, &base, text);
            before != view.ini_draft(id, file.name).map(|d| d.value.clone())
        };
        if changed {
            link.session.send(Command::PersistDrafts);
        }
    }

    /// Sends `file`'s draft for the server with profile id `id` to the host now.
    pub(in crate::ui) fn client_ini_save(&mut self, id: &str, file: &str) {
        if let Some(why) = self.client_why_for("iniEdit", id) {
            self.engine.toast_error(why);
            return;
        }
        if let Some(link) = self.client.as_ref() {
            let command = lock(&link.session.view).save_command(id, Some(file));
            link.session.send(command);
        }
    }

    /// Drops `file`'s draft for the server with profile id `id`, so the host's text shows again.
    pub(in crate::ui) fn client_ini_discard(&mut self, id: &str, file: &str) {
        let Some(link) = self.client.as_ref() else { return };
        {
            let mut view = lock(&link.session.view);
            view.drafts
                .retain(|d| !(d.profile_id == id && d.group == remote_host::INI_GROUP && d.field == file));
            view.saves.remove(id);
        }
        link.session.send(Command::PersistDrafts);
    }

    // -------------------------------------------------------------------------------------------------------
    // Players

    /// Reads the host's ban list, whitelist and player history for the server at `index` now and then, and
    /// puts them where the Players page looks. Only the selected tab shows its loading state.
    pub(in crate::ui) fn client_player_lists(&mut self, index: usize) -> Option<String> {
        let (id, _) = self.named(index)?;
        let host = self.client_host();
        let needs_lists = self.players.needs_host_lists(&id);
        let link = self.client.as_mut()?;
        let reads = [
            (format!("bans:{id}"), "bans", profile_path(&id, "bans")),
            (format!("whitelist:{id}"), "playerWhitelist", profile_path(&id, "players/whitelist")),
            (format!("history:{id}"), "playerHistory", profile_path(&id, "players/history")),
        ];
        for (key, operation, path) in &reads {
            link.read_now_and_then(key.clone(), operation, path.clone());
        }
        let (waiting, bans, whitelist, history) = {
            let view = lock(&link.session.view);
            let fresh = |key: &str, force: bool| {
                let f = view.reads.get(key)?;
                if !force && link.consumed.get(key).is_some_and(|at| *at == f.at) {
                    return None;
                }
                Some((f.at, f.result.clone()))
            };
            let selected = match self.tab {
                1 => Some((2, "player history")),
                2 => Some((0, "the ban list")),
                3 => Some((1, "the whitelist")),
                _ => None,
            };
            (
                selected.filter(|(i, _)| !view.reads.contains_key(&reads[*i].0)),
                fresh(&reads[0].0, needs_lists),
                fresh(&reads[1].0, needs_lists),
                fresh(&reads[2].0, needs_lists),
            )
        };
        let problem = waiting.map(|(_, list)| format!("Reading {list} from {host}"));
        if let Some((at, _)) = &bans {
            link.consumed.insert(reads[0].0.clone(), *at);
        }
        if let Some((at, _)) = &whitelist {
            link.consumed.insert(reads[1].0.clone(), *at);
        }
        if let Some((at, _)) = &history {
            link.consumed.insert(reads[2].0.clone(), *at);
        }
        // An incomplete reply is never an empty list. Replace would clear every target.
        let check_profile = |body: Value| {
            if body.get("profileId").is_some_and(|profile| profile.as_str() != Some(&id)) {
                Err(format!("{host} returned player data for a different server."))
            } else {
                Ok(body)
            }
        };
        let ids = |body: Value, field: &str| -> Result<Vec<String>, String> {
            let body = check_profile(body)?;
            let invalid = || format!("{host} returned an incomplete {field} list.");
            body[field]
                .as_array()
                .ok_or_else(invalid)?
                .iter()
                .map(|id| {
                    id.as_str()
                        .or_else(|| id["id"].as_str())
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_owned)
                        .ok_or_else(invalid)
                })
                .collect()
        };
        if needs_lists || bans.is_some() || whitelist.is_some() {
            self.players.show_host_lists(
                &id,
                bans.map(|(_, read)| read.and_then(|body| ids(body, "bans"))),
                whitelist.map(|(_, read)| read.and_then(|body| ids(body, "whitelist"))),
            );
        }
        if needs_lists {
            self.players.history_error = None;
        }
        if let Some((_, read)) = history {
            let result = read.and_then(check_profile).and_then(|body| {
                let invalid = || format!("{host} returned incomplete player history.");
                body["players"]
                    .as_array()
                    .ok_or_else(invalid)?
                    .iter()
                    .map(|p| {
                        let time = |field: &str| match p.get(field) {
                            Some(Value::Null) => Ok(String::new()),
                            Some(Value::String(s)) => Ok(s.clone()),
                            _ => Err(invalid()),
                        };
                        Ok(HistoryEntry {
                            name: p["name"].as_str().ok_or_else(invalid)?.to_owned(),
                            profile: p["profile"].as_str().unwrap_or_default().to_owned(),
                            id: p["id"].as_str().filter(|s| !s.trim().is_empty()).ok_or_else(invalid)?.to_owned(),
                            first_seen: time("firstSeen")?,
                            last_seen: time("lastSeen")?,
                            sessions: u32::try_from(p["sessions"].as_u64().ok_or_else(invalid)?).map_err(|_| invalid())?,
                        })
                    })
                    .collect::<Result<Vec<_>, String>>()
            });
            let listed = match result {
                Ok(listed) => listed,
                Err(error) => {
                    self.players.history_error = Some(error);
                    return problem;
                }
            };
            self.players.history_error = None;
            let mut config = self.engine.config();
            if let Some(server) = config.servers.get_mut(index).filter(|server| server.endpoint == id) {
                let same = server.history.len() == listed.len()
                    && server.history.iter().zip(&listed).all(|(was, now)| {
                        (&was.id, &was.name, &was.profile, &was.first_seen, &was.last_seen, was.sessions)
                            == (&now.id, &now.name, &now.profile, &now.first_seen, &now.last_seen, now.sessions)
                    });
                if !same {
                    server.history = std::sync::Arc::new(listed);
                }
            }
        }
        problem
    }

    /// Whether the host keeps a player history this window can show.
    pub(in crate::ui) fn client_has_history(&self) -> bool {
        self.link()
            .is_some_and(|link| lock(&link.session.view).has_operation("playerHistory"))
    }

    /// Asks the host to read its player lists again at once, after a change from this window.
    fn read_player_lists_soon(&mut self, id: &str) {
        if let Some(link) = self.client.as_mut() {
            for key in [format!("bans:{id}"), format!("whitelist:{id}")] {
                link.asked.remove(&key);
            }
        }
    }

    /// Adds and takes players off the whitelist of the server at `index` on the host.
    pub(in crate::ui) fn client_whitelist(&mut self, index: usize, edits: &[(String, bool)]) {
        let Some((id, name)) = self.named(index) else { return };
        let add: Vec<String> = edits.iter().filter(|(_, on)| *on).map(|(id, _)| id.clone()).collect();
        let remove: Vec<String> = edits.iter().filter(|(_, on)| !*on).map(|(id, _)| id.clone()).collect();
        self.client_send(Some(index), Built::whitelist(&id, &name, &add, &remove));
        self.read_player_lists_soon(&id);
    }

    // -------------------------------------------------------------------------------------------------------
    // Countdowns and jobs

    /// The newest job this window started on the host for `profile` with one of `operations`.
    fn job_of(&self, profile: &str, operations: &[&str]) -> Option<String> {
        let link = self.link()?;
        let view = lock(&link.session.view);
        view.commands
            .iter()
            .rev()
            .filter(|c| c.profile == profile && operations.contains(&c.operation()))
            .find_map(|c| match &c.outcome {
                Outcome::Accepted { job: Some(job) } => Some(job.clone()),
                _ => None,
            })
    }

    /// Cancels the countdown of the server at `index` on the host, whoever started it: the host's own
    /// countdown route when it has one, else the stop or restart this window started there.
    pub(in crate::ui) fn client_cancel_countdown(&mut self, index: usize) {
        let Some((id, name)) = self.named(index) else { return };
        if self.client_why("cancelCountdown").is_none() {
            self.client_send(Some(index), Built::cancel_countdown(&id, &name));
            return;
        }
        match self.job_of(&id, &["stop", "restart"]) {
            Some(job) => {
                self.client_send(Some(index), Built::cancel_job(&job, format!("Cancel the countdown of {name}")));
            }
            None => self.toast_not_supported("Cancelling a countdown this window didn't start"),
        }
    }

    /// Cancels the update of the server at `index` that this window started on the host.
    pub(in crate::ui) fn client_cancel_update(&mut self, index: usize) {
        let Some((id, name)) = self.named(index) else { return };
        if self.client_why("cancelUpdate").is_none() {
            self.client_send(Some(index), Built::cancel_update(&id, &name));
            return;
        }
        match self.job_of(&id, &["update"]) {
            Some(job) => {
                self.client_send(Some(index), Built::cancel_job(&job, format!("Cancel the update of {name}")));
            }
            None => self.toast_not_supported("Cancelling an update this window didn't start"),
        }
    }

    /// Why a setting can't be changed on this host (its stored value is kept), or None on this PC's own Hub and a
    /// host that supports it.
    pub(in crate::ui) fn client_field_why(&self, field: &str) -> Option<&'static str> {
        self.link()
            .and_then(|link| remote_host::field_unsupported(field, &lock(&link.session.view).features))
    }

    /// Why the host keeps a setting it has from this access key. None on this PC's own Hub.
    pub(in crate::ui) fn client_field_refusal(&self, field: &str) -> Option<String> {
        let link = self.link()?;
        let why = lock(&link.session.view).field_refusal(field, &link.host_name());
        why
    }

    /// What the server at `index` waits in line to do on the host, in words that follow "to".
    pub(in crate::ui) fn client_waiting(&self, index: usize) -> Option<String> {
        let (id, _) = self.named(index)?;
        self.link()
            .and_then(|link| lock(&link.session.view).waiting.get(&id).map(|job| job.action.clone()))
    }

    pub(in crate::ui) fn client_start_wait_reason(&self) -> Option<String> {
        self.link().and_then(|link| lock(&link.session.view).start_wait_reason.clone())
    }

    /// How many servers wait in line on the host.
    pub(in crate::ui) fn client_waiting_count(&self) -> usize {
        self.link().map_or(0, |link| lock(&link.session.view).waiting.len())
    }

    /// Takes the server at `index` out of the host's waiting line.
    pub(in crate::ui) fn client_cancel_waiting(&mut self, index: usize) {
        let Some((id, name)) = self.named(index) else { return };
        self.client_send(Some(index), Built::cancel_queued(&id, &name));
    }

    /// Cancels every countdown on the host, one request per server that is stopping.
    pub(in crate::ui) fn client_cancel_countdowns(&mut self) {
        let stopping: Vec<usize> = self
            .engine
            .live()
            .iter()
            .enumerate()
            .filter(|(_, live)| live.state == State::Stopping)
            .map(|(index, _)| index)
            .collect();
        if self.client_why("cancelQueue").is_none() {
            self.client_send(None, Built::cancel_queue("countdowns", "Cancel every countdown"));
            return;
        }
        if stopping.is_empty() {
            self.engine.toast("No server is counting down");
        }
        for index in stopping {
            self.client_cancel_countdown(index);
        }
    }

    fn toast_not_supported(&self, what: &str) {
        self.engine
            .toast_error(format!("{what} is not supported by this host ({}).", self.client_host()));
    }

    // -------------------------------------------------------------------------------------------------------
    // The Overview's Manage section

    /// The Overview's Manage section on a host's screens: copying, moving and removing the server and setting
    /// its folder, each on the host, with folders typed as the host sees them.
    pub(in crate::ui) fn client_manage(&mut self, ui: &mut Ui, index: usize, stopped: bool) {
        let Some((id, _)) = self.named(index) else { return };
        let others = self.engine.config().servers.len() > 1;
        let stop_first = (!stopped).then(|| "Stop the server first".to_owned());
        card(ui, |ui| {
            card_title(ui, "Manage");
            ui.horizontal_wrapped(|ui| {
                let why = self.client_why("profileCopy");
                if explained(
                    icon_button_if(ui, why.is_none(), icon::COPY, "Copy server...", Look::Plain),
                    why.as_deref(),
                )
                .on_hover_text("New server on the host with the same settings, and its files too once it is stopped")
                .clicked()
                {
                    let (name, folder) = {
                        let config = self.engine.config();
                        let server = &config.servers[index];
                        (format!("{} copy", server.name), String::new())
                    };
                    self.client_ask_open(Ask::Copy {
                        id: id.clone(),
                        name,
                        folder,
                        with_files: stopped,
                        browse: false,
                    });
                }
                let why = stop_first.clone().or_else(|| self.client_why("profileMove"));
                if explained(
                    ui.add_enabled(why.is_none(), egui::Button::new("Move or rename folder...")),
                    why.as_deref(),
                )
                .clicked()
                {
                    let folder = self.engine.config().servers[index].folder.clone();
                    self.client_ask_open(Ask::Move {
                        id: id.clone(),
                        folder,
                        browse: false,
                    });
                }
                let why = stop_first.clone().or_else(|| self.client_why("profileFolder"));
                if explained(
                    ui.add_enabled(why.is_none(), egui::Button::new("Use another folder...")),
                    why.as_deref(),
                )
                .on_hover_text("Points this server at a folder already on the host, moving nothing")
                .clicked()
                {
                    let folder = self.engine.config().servers[index].folder.clone();
                    self.client_ask_open(Ask::Folder {
                        id: id.clone(),
                        folder,
                        browse: false,
                    });
                }
                let why = (!others)
                    .then(|| super::super::menus::NO_OTHERS.to_owned())
                    .or_else(|| self.client_why("settingsCopy"));
                if explained(
                    icon_button_if(ui, why.is_none(), icon::COPY, super::super::menus::COPY_GAME_SETTINGS, Look::Plain),
                    why.as_deref(),
                )
                .clicked()
                {
                    self.client_ask_open(Ask::CopySettings {
                        id: id.clone(),
                        to: Vec::new(),
                    });
                }
                let has_mods = self.engine.config().servers.get(index).is_some_and(|s| !s.mods.is_empty());
                let why = (!others)
                    .then(|| super::super::menus::NO_OTHERS.to_owned())
                    .or_else(|| (!has_mods).then(|| "This server has no mods to copy".to_owned()))
                    .or_else(|| self.client_mods_copy_refusal(crate::mods::ModCopyOptions::default()))
                    .or_else(|| self.client_why_for("modCopy", &id));
                if explained(
                    icon_button_if(ui, why.is_none(), icon::COPY, "Copy mods to...", Look::Plain),
                    why.as_deref(),
                )
                .clicked()
                {
                    self.client_ask_open(Ask::CopyMods {
                        id: id.clone(),
                        to: None,
                        confirm_replace: None,
                        options: crate::mods::ModCopyOptions::default(),
                    });
                }
            });
            self.client_import_files(ui, index, stopped);
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                let why = stop_first.clone().or_else(|| self.client_why_for("wipe", &id));
                if explained(ui.add_enabled(why.is_none(), styled("Wipe world", Look::Danger)), why.as_deref()).clicked() {
                    self.dialog = Some(Dialog::Wipe(index));
                }
                let why = stop_first.clone().or_else(|| self.client_why("profileRemove"));
                if explained(
                    ui.add_enabled(why.is_none(), styled("Remove from app...", Look::Danger)),
                    why.as_deref(),
                )
                .clicked()
                {
                    self.client_ask_open(Ask::Remove {
                        id: id.clone(),
                        delete_files: false,
                    });
                }
            });
        });
    }

    pub(in crate::ui) fn client_mods_copy_refusal(&self, _options: crate::mods::ModCopyOptions) -> Option<String> {
        if let Some(why) = self.client_why("modCopy") {
            return Some(why);
        }
        if self.client_why("modCopyRevision").is_some() {
            return Some("Update the host before copying mods so it can verify the preview.".into());
        }
        None
    }

    /// Why the mods of `source` can't be copied onto `target`: the host changes only a server it gives Control of.
    pub(in crate::ui) fn client_mods_copy_kept(&self, source: &str, target: &str) -> Option<String> {
        let view = lock(&self.link()?.session.view);
        let kept = view.access_refusal("modCopy", source).or_else(|| view.server_refusal(target, true));
        kept.map(str::to_owned)
    }

    pub(in crate::ui) fn client_ask_open(&mut self, ask: Ask) {
        if let Some(link) = self.client.as_mut() {
            link.pages.ask = Some(ask);
        }
    }

    /// The questions the pages opened, drawn each frame until answered.
    pub(super) fn client_ask(&mut self, ctx: &egui::Context) {
        let Some(link) = self.client.as_mut() else { return };
        let Some(mut ask) = link.pages.ask.take() else { return };
        let host = link.host_name();
        let Some(index) = self.index_of(ask.id()) else {
            self.engine.toast_error("This server changed on the host, so nothing was done.");
            return;
        };
        let (id, server) = self.named(index).unwrap_or_default();
        let names: Vec<(String, String)> = self
            .engine
            .config()
            .servers
            .iter()
            .filter(|s| s.endpoint != id)
            .map(|s| (s.endpoint.clone(), s.name.clone()))
            .collect();
        let mut send = None;
        let moving = matches!(ask, Ask::Move { .. });
        let pressed = match &mut ask {
            Ask::Copy {
                name,
                folder,
                with_files,
                browse,
                ..
            } => {
                let button = format!("Copy on {host}");
                let why = (name.trim().is_empty() || folder.trim().is_empty()).then_some("Give it a name and a folder on the host");
                let picked = &mut None;
                let pressed = question(
                    ctx,
                    &format!("Copy {server} on {host}?"),
                    |ui| {
                        ui.label("Name");
                        ui.add(egui::TextEdit::singleline(name).desired_width(320.0));
                        ui.label(format!("Install folder, as {host} sees it"));
                        folder_field(ui, folder, browse);
                        *picked = pick_folder_later(ui, ("host-copy-folder", &id), std::mem::take(browse));
                        tick(ui, with_files, "Copy its files too").on_hover_text("The server must be stopped for its files to be copied");
                    },
                    &[(button.as_str(), Look::Primary, why)],
                );
                if let Some(path) = picked.take() {
                    *folder = path;
                }
                if pressed == Some(1) {
                    send = Some(Built::copy(&id, &server, name.trim(), folder.trim(), *with_files));
                }
                pressed
            }
            Ask::Move { folder, browse, .. } | Ask::Folder { folder, browse, .. } => {
                let (title, button) = if moving {
                    (format!("Move {server} on {host}?"), format!("Preview on {host}"))
                } else {
                    (format!("Point {server} at another folder on {host}?"), format!("Use it on {host}"))
                };
                let why = folder.trim().is_empty().then_some("Type a folder as the host sees it");
                let picked = &mut None;
                let pressed = question(
                    ctx,
                    &title,
                    |ui| {
                        ui.label(if moving {
                            "The server's files move to this folder on the host. The host says what it would move before anything is done."
                        } else {
                            "The server uses this folder from now on. Nothing is moved or copied."
                        });
                        folder_field(ui, folder, browse);
                        *picked = pick_folder_later(ui, ("host-move-folder", &id), std::mem::take(browse));
                    },
                    &[(button.as_str(), Look::Primary, why)],
                );
                if let Some(path) = picked.take() {
                    *folder = path;
                }
                if pressed == Some(1) {
                    send = Some(if moving {
                        Built::move_folder(&id, &server, folder.trim())
                    } else {
                        Built::folder(&id, &server, folder.trim())
                    });
                }
                pressed
            }
            Ask::Remove { delete_files, .. } => {
                let button = format!("Preview on {host}");
                let pressed = question(
                    ctx,
                    &format!("Remove {server} from {host}?"),
                    |ui| {
                        ui.label("The host says what it would remove before anything is done.");
                        tick(ui, delete_files, "Also delete its install folder on the host");
                    },
                    &[(button.as_str(), Look::Danger, None)],
                );
                if pressed == Some(1) {
                    send = Some(Built::remove(&id, &server, *delete_files));
                }
                pressed
            }
            Ask::CopySettings { to, .. } => {
                let kept = |other: &str| {
                    let at = self.engine.config().servers.iter().position(|s| s.endpoint == other);
                    let state = at.and_then(|at| self.engine.state_of(at));
                    state.map_or(Some("Stop it first"), dialogs::cannot_take_a_copy)
                };
                let rows: Vec<(&(String, String), Option<&str>)> = names.iter().map(|row| (row, kept(&row.0))).collect();
                // One that started or went meanwhile is no longer chosen.
                to.retain(|id| rows.iter().any(|((other, _), kept)| other == id && kept.is_none()));
                // Only by the folders this app has read from the host so far.
                let also = {
                    let config = self.engine.config();
                    let chosen: Vec<_> = config.servers.iter().filter(|s| to.contains(&s.endpoint)).map(Into::into).collect();
                    dialogs::also_changed(&config.servers, &chosen)
                };
                let unsent = self.client.as_ref().is_some_and(|link| {
                    let view = lock(&link.session.view);
                    crate::ini::LOCKED_FILES.iter().any(|file| view.ini_draft(&id, file).is_some())
                });
                let button = match to.len() {
                    0 => format!("Replace settings on {host}"),
                    count => format!("Replace settings of {} on {host}", plural(count, "server")),
                };
                let why = to.is_empty().then_some("Choose at least one stopped server");
                let pressed = question(
                    ctx,
                    &format!("Copy the game settings of {server} to which servers on {host}?"),
                    |ui| {
                        let free = rows.iter().filter(|(_, kept)| kept.is_none());
                        let mut all = to.len() == free.clone().count();
                        if free.clone().count() > 1 && tick(ui, &mut all, RichText::new("All servers").strong()).changed() {
                            *to = free.filter(|_| all).map(|((other, _), _)| other.clone()).collect();
                        }
                        for ((other, name), kept) in &rows {
                            let mut on = to.contains(other);
                            ui.horizontal_wrapped(|ui| {
                                if tick_if(ui, kept.is_none(), &mut on, name.as_str()).changed() {
                                    to.retain(|id| id != other);
                                    to.extend(on.then(|| other.clone()));
                                }
                                if let Some(why) = kept {
                                    ui.colored_label(MUTED, *why);
                                }
                            });
                        }
                        ui.label(
                            "This replaces every game setting on the chosen servers. Each keeps its own name, folder, ports and passwords.",
                        );
                        if unsent {
                            ui.label(format!("Your edits to {server} that aren't saved on {host} yet aren't copied."));
                        }
                        if let Some(also) = also {
                            ui.colored_label(WARN, also);
                        }
                    },
                    &[(button.as_str(), Look::Danger, why)],
                );
                if pressed == Some(1) {
                    // The host does and answers each by itself, so one it refuses leaves the rest to go on.
                    let copies: Vec<Built> = names
                        .iter()
                        .filter(|(other, _)| to.contains(other))
                        .map(|(other, name)| Built::settings_copy(&id, &server, other, name))
                        .collect();
                    for copy in copies {
                        self.client_send(Some(index), copy);
                    }
                }
                pressed
            }
            Ask::CopyMods {
                to,
                options,
                confirm_replace,
                ..
            } => {
                let (source_server, target_server) = {
                    let config = self.engine.config();
                    let source = config.servers.get(index).cloned();
                    let target = to
                        .as_deref()
                        .and_then(|target_id| config.servers.iter().find(|s| s.endpoint == target_id).cloned());
                    (source, target)
                };
                let preview = source_server
                    .as_ref()
                    .zip(target_server.as_ref())
                    .map(|(src, dst)| crate::mods::preview_mod_copy(src, dst, *options));
                let revision = source_server
                    .as_ref()
                    .zip(target_server.as_ref())
                    .map(|(src, dst)| crate::mods::mod_copy_revision(src, dst, *options));
                if *confirm_replace != revision {
                    *confirm_replace = None;
                }
                let button = if confirm_replace.is_some() {
                    format!("Yes, replace on {host}")
                } else if options.replace {
                    format!("Replace on {host}")
                } else {
                    format!("Copy on {host}")
                };
                let cap_why = self
                    .client_mods_copy_refusal(*options)
                    .or_else(|| self.client_mods_copy_kept(&id, to.as_deref()?));
                let why = if revision.is_none() {
                    Some("Choose a server".to_owned())
                } else if preview.as_ref().is_some_and(|p| p.selected_count == 0) {
                    Some("No mods match the selected options".to_owned())
                } else if preview.as_ref().is_some_and(|p| !p.would_change) {
                    Some("This server already matches the selected mods".to_owned())
                } else {
                    cap_why
                };
                let look = if options.replace { Look::Danger } else { Look::Primary };
                let pressed = question(
                    ctx,
                    &format!("Copy the mods of {server} on {host}?"),
                    |ui| {
                        ui.label("To which server? Mod INI settings stay in GameUserSettings.ini (use Copy settings for those).");
                        for (other, name) in &names {
                            if ui.radio(to.as_deref() == Some(other.as_str()), name).clicked() {
                                *to = Some(other.clone());
                            }
                        }
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if chip(ui, !options.replace, "Merge") {
                                options.replace = false;
                            }
                            if chip(ui, options.replace, "Replace") {
                                options.replace = true;
                            }
                        });
                        ui.horizontal_wrapped(|ui| {
                            tick(ui, &mut options.include_passive, "Include passive");
                            tick(ui, &mut options.include_disabled, "Include disabled");
                            tick(ui, &mut options.include_dev, "Include dev");
                        });
                        if let Some(preview) = &preview {
                            show_mod_copy_preview(ui, preview);
                        }
                    },
                    &[(button.as_str(), look, why.as_deref())],
                );
                if pressed == Some(1) && options.replace && confirm_replace.is_none() {
                    *confirm_replace = revision;
                    None
                } else if let (Some(1), Some(target), Some(revision)) = (pressed, to.as_ref(), revision) {
                    let target_name = names.iter().find(|(o, _)| o == target).map(|(_, n)| n.clone()).unwrap_or_default();
                    send = Some(Built::mods_copy(&id, &server, target, &target_name, *options, &revision));
                    pressed
                } else {
                    pressed
                }
            }
            Ask::Restore { backup, scope, one, .. } => {
                let button = format!("Preview on {host}");
                let picked_one = RESTORE_SCOPES.get(*scope).is_some_and(|(name, _)| *name == "one");
                let why = (picked_one && one.trim().is_empty()).then_some("Type the file's path inside the backup");
                let pressed = question(
                    ctx,
                    &format!("Restore {backup} to {server} on {host}?"),
                    |ui| {
                        ui.label("What to put back. The host says what it would replace before anything is done.");
                        for (at, (_, words)) in RESTORE_SCOPES.iter().enumerate() {
                            ui.radio_value(scope, at, *words);
                        }
                        if RESTORE_SCOPES.get(*scope).is_some_and(|(name, _)| *name == "one") {
                            ui.add(
                                egui::TextEdit::singleline(one)
                                    .hint_text("Path inside the backup, like SavedArks/Abc.arkprofile")
                                    .desired_width(380.0),
                            );
                        }
                    },
                    &[(button.as_str(), Look::Danger, why)],
                );
                if pressed == Some(1) {
                    let (name, _) = RESTORE_SCOPES[(*scope).min(RESTORE_SCOPES.len() - 1)];
                    let file = (name == "one").then(|| one.trim());
                    send = Some(Built::restore(&id, &server, backup, name, file));
                }
                pressed
            }
            Ask::ModImport {
                folder,
                copy_files,
                browse,
                ..
            } => {
                let button = format!("Import on {host}");
                let why = folder.trim().is_empty().then_some("Type a folder as the host sees it");
                let picked = &mut None;
                let pressed = question(
                    ctx,
                    &format!("Add the mods of another install on {host} to {server}?"),
                    |ui| {
                        ui.label(format!("Another server's folder, as {host} sees it."));
                        folder_field(ui, folder, browse);
                        *picked = pick_folder_later(ui, ("host-mod-import", &id), std::mem::take(browse));
                        tick(ui, copy_files, "Copy their downloaded files too");
                    },
                    &[(button.as_str(), Look::Primary, why)],
                );
                if let Some(path) = picked.take() {
                    *folder = path;
                }
                if pressed == Some(1) {
                    send = Some(Built::mods_import(&id, &server, folder.trim(), *copy_files));
                }
                pressed
            }
        };
        match pressed {
            Some(_) => {
                if let Some(built) = send {
                    self.client_send(Some(index), built);
                }
            }
            None => {
                if let Some(link) = self.client.as_mut() {
                    link.pages.ask = Some(ask);
                }
            }
        }
    }

    // -------------------------------------------------------------------------------------------------------
    // Dialogs this PC's pages open, answered on a host's screens

    /// Answers the dialogs `answers` names: each asks the host, naming it on its button, or changes this
    /// window's copy where the page would change this PC's.
    pub(super) fn client_page_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.dialog.take() else { return };
        let host = self.client_host();
        let index = match &dialog {
            Dialog::ConfirmBan { index, .. }
            | Dialog::ConfirmUnban { index, .. }
            | Dialog::ConfirmAdmin { index, .. }
            | Dialog::ImportAdmins { index, .. }
            | Dialog::CopyList { index, .. }
            | Dialog::CopyToAll { index, .. }
            | Dialog::ResetPage { index, .. }
            | Dialog::ConfirmPreset { index, .. }
            | Dialog::CleanMods(index)
            | Dialog::ResetMods { index, .. }
            | Dialog::RemoveMods(index)
            | Dialog::UndoRestore { index, .. }
            | Dialog::ImportMods { index, .. }
            | Dialog::CopyMods { index, .. }
            | Dialog::RemoveMod { index, .. } => *index,
            _ => return,
        };
        let Some(now) = self.asked_about(index) else {
            self.engine.toast_error("This server changed on the host, so nothing was done.");
            self.forget_question();
            return;
        };
        let Some((id, server)) = self.named(now) else { return };
        let all: Vec<(usize, String, String)> = self
            .engine
            .config()
            .servers
            .iter()
            .enumerate()
            .map(|(at, s)| (at, s.endpoint.clone(), s.name.clone()))
            .collect();
        let mut sends: Vec<(usize, Built)> = Vec::new();
        let mut acts: Vec<(usize, Act)> = Vec::new();
        let banning = matches!(dialog, Dialog::ConfirmBan { .. });
        let files_question = match &dialog {
            Dialog::CleanMods(_) => Some((
                format!("Clean up the mods folder of {server} on {host}?"),
                Built::mod_clean(&id, &server),
                Look::Danger,
            )),
            Dialog::ResetMods { .. } => Some((
                format!("Download every mod of {server} again on {host}?"),
                Built::mod_reset(&id, &server),
                Look::Danger,
            )),
            Dialog::RemoveMods(_) => Some((
                format!("Remove every mod from {server} on {host}?"),
                Built::mods_remove_all(&id, &server),
                Look::Danger,
            )),
            Dialog::UndoRestore { .. } => Some((
                format!("Undo the last restore of {server} on {host}?"),
                Built::undo_restore(&id, &server),
                Look::Danger,
            )),
            _ => None,
        };
        let pressed = match &mut dialog {
            Dialog::ConfirmBan { id: player, name, .. } | Dialog::ConfirmUnban { id: player, name, .. } => {
                let verb = if banning { "Ban" } else { "Unban" };
                let one = format!("{verb} on {host}");
                let every = format!("{verb} on every server on {host}");
                let bans_why = self.client_why("bansEdit");
                let single_act = if banning {
                    Act::Ban(player.clone())
                } else {
                    Act::Unban(player.clone())
                };
                let single_why = bans_why.as_ref().and_then(|_| self.client_refusal(&single_act));
                let mut buttons = vec![(
                    one.as_str(),
                    if banning { Look::Danger } else { Look::Primary },
                    single_why.as_deref(),
                )];
                if all.len() > 1 {
                    buttons.push((every.as_str(), Look::Plain, single_why.as_deref()));
                }
                let pressed = question(ctx, &format!("{verb} {name} on {server} on {host}?"), |_| {}, &buttons);
                let targets: Vec<&(usize, String, String)> = match pressed {
                    Some(1) => all.iter().filter(|(at, ..)| *at == now).collect(),
                    Some(2) => all.iter().collect(),
                    _ => Vec::new(),
                };
                for (at, profile, target) in targets {
                    if bans_why.is_none() {
                        let (add, remove) = if banning {
                            (vec![player.clone()], Vec::new())
                        } else {
                            (Vec::new(), vec![player.clone()])
                        };
                        sends.push((*at, Built::bans(profile, target, &add, &remove)));
                    } else {
                        acts.push((*at, single_act.clone()));
                    }
                }
                pressed
            }
            Dialog::ConfirmAdmin {
                id: player, name, admin, ..
            } => {
                let (title, verb) = if *admin {
                    (
                        format!("Make {name} an admin on {server} on {host}?"),
                        format!("Make admin on {host}"),
                    )
                } else {
                    (
                        format!("Take admin from {name} on {server} on {host}?"),
                        format!("Take admin on {host}"),
                    )
                };
                let pressed = question(
                    ctx,
                    &title,
                    |ui| drop(ui.label("Admins can use every console command in the game.")),
                    &[(verb.as_str(), Look::Primary, None)],
                );
                if pressed == Some(1) {
                    let change = if *admin {
                        AdminChange::Grant(player.clone())
                    } else {
                        AdminChange::Revoke(player.clone())
                    };
                    sends.push((now, Built::admins(&id, &server, change, &self.admin_revision(&id))));
                }
                pressed
            }
            Dialog::ImportAdmins { import, .. } => {
                let add = format!("Add them on {host}");
                let replace = format!("Replace the list on {host}");
                let pressed = question(
                    ctx,
                    &format!("Import {} to {server} on {host}?", plural(import.ids.len(), "admin")),
                    |ui| drop(ui.label(import.ignored())),
                    &[(add.as_str(), Look::Primary, None), (replace.as_str(), Look::Danger, None)],
                );
                let change = match pressed {
                    Some(1) => Some(AdminChange::Add(import.ids.clone())),
                    Some(2) => Some(AdminChange::Set(import.ids.clone())),
                    _ => None,
                };
                if let Some(change) = change {
                    sends.push((now, Built::admins(&id, &server, change, &self.admin_revision(&id))));
                }
                pressed
            }
            Dialog::CopyToAll { targets, .. } => {
                let Some(link) = self.client.as_mut() else { return };
                if link.copy_list_ids.is_none() {
                    let view = lock(&link.session.view);
                    link.copy_admin_revisions = all
                        .iter()
                        .filter_map(|(_, ep, _)| {
                            let revision = view.settings.get(ep)?["revisions"]["admin_lists"].as_str()?;
                            (!revision.is_empty()).then(|| (ep.clone(), revision.to_owned()))
                        })
                        .collect();
                    link.copy_list_ids = view
                        .settings
                        .get(&id)
                        .and_then(|data| data["settings"]["admin_lists"]["admins"].as_array())
                        .and_then(|ids| ids.iter().map(|v| v.as_str().map(str::to_owned)).collect());
                }
                let Some(admins) = link.copy_list_ids.as_ref().filter(|_| link.copy_admin_revisions.contains_key(&id)) else {
                    self.engine
                        .toast_error("The host's admin list is unavailable. Reload it before copying.");
                    self.forget_question();
                    return;
                };
                let map = self.copy_targets.get_or_insert_with(|| {
                    targets
                        .iter()
                        .filter_map(|(at, _, _)| all.iter().find(|(i, ..)| i == at).map(|(_, ep, _)| (*at, ep.clone())))
                        .collect()
                });
                let chosen: Vec<String> = targets
                    .iter()
                    .filter(|(_, _, on)| *on)
                    .filter_map(|(at, _, _)| map.iter().find(|(i, _)| i == at).map(|(_, ep)| ep.clone()))
                    .collect();
                let button = format!("Copy on {host}");
                let why = if chosen.is_empty() {
                    Some("Turn on at least one server")
                } else if chosen.iter().any(|ep| !link.copy_admin_revisions.contains_key(ep)) {
                    Some("Reload the selected servers' admin lists before copying")
                } else {
                    None
                };
                let pressed = question(
                    ctx,
                    &format!("Copy the admin list of {server} to which servers on {host}?"),
                    |ui| {
                        for (_, name, on) in targets.iter_mut() {
                            tick(ui, on, name.as_str());
                        }
                        if admins.is_empty() {
                            ui.colored_label(WARN, "This list is empty. Copying removes all admins from each selected server.");
                        } else {
                            ui.label(format!(
                                "{} will replace each selected server's admin list.",
                                plural(admins.len(), "admin")
                            ));
                        }
                    },
                    &[(button.as_str(), Look::Primary, why)],
                );
                if pressed == Some(1) {
                    let unchanged = lock(&link.session.view).settings.get(&id).is_some_and(|data| {
                        data["revisions"]["admin_lists"].as_str() == link.copy_admin_revisions.get(&id).map(String::as_str)
                            && data["settings"]["admin_lists"]["admins"] == json!(admins)
                    });
                    if !unchanged {
                        self.engine
                            .toast_error("The admin list changed. Review it and start the copy again.");
                        self.forget_question();
                        return;
                    }
                    let mut missing = 0usize;
                    for ep in &chosen {
                        if let Some((at, profile, target)) = all.iter().find(|(_, p, _)| p == ep) {
                            let revision = &link.copy_admin_revisions[profile];
                            sends.push((*at, Built::admins(profile, target, AdminChange::Set(admins.clone()), revision)));
                        } else {
                            missing += 1;
                        }
                    }
                    if missing > 0 {
                        self.engine.toast_error(format!(
                            "{} changed or disappeared on {host}, so it was skipped.",
                            plural(missing, "chosen server")
                        ));
                    }
                }
                pressed
            }
            Dialog::CopyList { what, targets, .. } => {
                let bans = *what == "ban list";
                if !self.players.can_copy_host_list(&id, bans) {
                    self.engine
                        .toast_error(format!("The {what} is no longer available. Reload it before copying."));
                    self.forget_question();
                    return;
                }
                let Some(link) = self.client.as_mut() else { return };
                let ids = link.copy_list_ids.get_or_insert_with(|| self.players.listed(bans));
                let map = self.copy_targets.get_or_insert_with(|| {
                    targets
                        .iter()
                        .filter_map(|(at, _, _)| all.iter().find(|(i, ..)| i == at).map(|(_, ep, _)| (*at, ep.clone())))
                        .collect()
                });
                let chosen: Vec<String> = targets
                    .iter()
                    .filter(|(_, _, on)| *on)
                    .filter_map(|(at, _, _)| map.iter().find(|(i, _)| i == at).map(|(_, ep)| ep.clone()))
                    .collect();
                let merge = format!("Merge on {host}");
                let replace = format!("Replace on {host}");
                let why = chosen.is_empty().then_some("Turn on at least one server");
                let what = *what;
                let pressed = question(
                    ctx,
                    &format!("Copy the {what} of {server} to which servers on {host}?"),
                    |ui| {
                        ui.label(plural(ids.len(), "player"));
                        for (_, name, on) in targets.iter_mut() {
                            tick(ui, on, name.as_str());
                        }
                        ui.label(RichText::new("Merge adds the players to those servers' lists. Replace makes each list exactly this one. One request per server.").color(MUTED));
                    },
                    &[(merge.as_str(), Look::Primary, why), (replace.as_str(), Look::Danger, why)],
                );
                if let Some(button @ (1 | 2)) = pressed {
                    if *ids != self.players.listed(bans) {
                        self.engine
                            .toast_error(format!("The {what} changed. Review it and start the copy again."));
                        self.forget_question();
                        return;
                    }
                    let mut missing = 0usize;
                    for ep in &chosen {
                        let Some((at, profile, target)) = all.iter().find(|(_, p, _)| p == ep) else {
                            missing += 1;
                            continue;
                        };
                        let built = match (button, bans) {
                            (2, _) => Built::list_set(profile, target, bans, ids),
                            _ if ids.is_empty() => continue,
                            (_, true) => Built::bans(profile, target, ids, &[]),
                            (_, false) => Built::whitelist(profile, target, ids, &[]),
                        };
                        sends.push((*at, built));
                    }
                    if missing > 0 {
                        self.engine.toast_error(format!(
                            "{} changed or disappeared on {host}, so it was skipped.",
                            plural(missing, "chosen server")
                        ));
                    }
                }
                pressed
            }
            Dialog::ImportMods { list, with_files, .. } => {
                let on = self.engine.config().servers.get(now).map(|s| s.mods.clone()).unwrap_or_default();
                let ids: Vec<u64> = list.iter().map(|(id, _)| *id).filter(|id| !on.contains(id)).collect();
                let button = format!("Add on {host}");
                let why = if ids.is_empty() {
                    Some("They are all on this server already".to_owned())
                } else {
                    self.client_why("modAdd")
                };
                let files = *with_files;
                let pressed = question(
                    ctx,
                    &format!("Add {} to {server} on {host}?", plural(ids.len(), "mod")),
                    |ui| {
                        if files {
                            ui.label("Their files aren't copied from this PC; the game downloads them on the host at the next start.");
                        } else {
                            ui.label("They install the next time the server starts.");
                        }
                    },
                    &[(button.as_str(), Look::Primary, why.as_deref())],
                );
                if pressed == Some(1) {
                    sends.push((now, Built::mods_add(&id, &server, &ids)));
                }
                pressed
            }
            Dialog::CopyMods {
                from,
                options,
                confirm_replace,
                ..
            } => {
                let (sources, target_server) = {
                    let config = self.engine.config();
                    let sources: Vec<(usize, String, String, usize)> = config
                        .servers
                        .iter()
                        .enumerate()
                        .filter(|(at, s)| *at != now && !s.mods.is_empty())
                        .map(|(at, s)| (at, s.endpoint.clone(), s.name.clone(), s.mods.len()))
                        .collect();
                    let target = config.servers.get(now).cloned();
                    (sources, target)
                };
                if from.as_deref().is_none_or(|picked| !sources.iter().any(|(_, ep, ..)| ep == picked)) {
                    *from = sources.first().map(|(_, ep, ..)| ep.clone());
                    *confirm_replace = None;
                }
                let picked_source = from
                    .as_deref()
                    .and_then(|picked| sources.iter().find(|(_, ep, ..)| ep == picked).cloned());
                let source_server = picked_source
                    .as_ref()
                    .and_then(|(src_at, ..)| self.engine.config().servers.get(*src_at).cloned());
                let preview = source_server
                    .as_ref()
                    .zip(target_server.as_ref())
                    .map(|(src, dst)| crate::mods::preview_mod_copy(src, dst, *options));
                let revision = source_server
                    .as_ref()
                    .zip(target_server.as_ref())
                    .map(|(src, dst)| crate::mods::mod_copy_revision(src, dst, *options));
                if *confirm_replace != revision {
                    *confirm_replace = None;
                }
                let target_running = matches!(self.engine.state_of(now), Some(State::Starting | State::Running | State::Stopping));
                let why = if revision.is_none() {
                    Some("No other server on this host has mods to copy".to_owned())
                } else if preview.as_ref().is_some_and(|p| p.selected_count == 0) {
                    Some("No mods match the selected options".to_owned())
                } else if preview.as_ref().is_some_and(|p| !p.would_change) {
                    Some("This server already has all matching mods".to_owned())
                } else {
                    self.client_mods_copy_refusal(*options)
                        .or_else(|| self.client_mods_copy_kept(from.as_deref()?, &id))
                };
                let button = if !options.replace {
                    format!("Copy on {host}")
                } else if confirm_replace.is_some() {
                    format!("Yes, replace on {host}")
                } else {
                    format!("Replace on {host}")
                };
                let look = if options.replace { Look::Danger } else { Look::Primary };
                let pressed = question(
                    ctx,
                    &format!("Copy mods to {server} on {host}?"),
                    |ui| {
                        if sources.is_empty() {
                            ui.label("No other server on this host has mods configured.");
                            return;
                        }
                        ui.label("Copy from which server? Mod INI settings stay in GameUserSettings.ini (use Copy settings for those).");
                        for (_, ep, name, count) in &sources {
                            let label = format!("{name} ({})", plural(*count, "mod"));
                            if ui.radio(from.as_deref() == Some(ep.as_str()), label).clicked() {
                                *from = Some(ep.clone());
                                *confirm_replace = None;
                            }
                        }
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if chip(ui, !options.replace, "Merge") {
                                options.replace = false;
                                *confirm_replace = None;
                            }
                            if chip(ui, options.replace, "Replace") {
                                options.replace = true;
                                *confirm_replace = None;
                            }
                        });
                        ui.horizontal_wrapped(|ui| {
                            if tick(ui, &mut options.include_passive, "Include passive").changed() {
                                *confirm_replace = None;
                            }
                            if tick(ui, &mut options.include_disabled, "Include disabled").changed() {
                                *confirm_replace = None;
                            }
                            if tick(ui, &mut options.include_dev, "Include dev").changed() {
                                *confirm_replace = None;
                            }
                        });
                        if target_running {
                            ui.label(RichText::new(format!("{server} is running. Mod changes apply after a restart.")).color(WARN));
                        }
                        if let Some(preview) = &preview {
                            show_mod_copy_preview(ui, preview);
                            if confirm_replace.is_some() && options.replace {
                                ui.label(
                                    RichText::new(format!(
                                        "Click again to replace {server}'s mod list on {host} (removes {}).",
                                        plural(preview.removed.len(), "mod")
                                    ))
                                    .color(WARN),
                                );
                            }
                        }
                    },
                    &[(button.as_str(), look, why.as_deref())],
                );
                if pressed == Some(1) {
                    if options.replace && confirm_replace.is_none() {
                        *confirm_replace = revision;
                        None
                    } else if let (Some((src_at, src_ep, src_name, _)), Some(revision)) = (picked_source, revision) {
                        let built = Built::mods_copy(&src_ep, &src_name, &id, &server, *options, &revision);
                        sends.push((src_at, built));
                        Some(1)
                    } else {
                        Some(0)
                    }
                } else {
                    pressed
                }
            }
            Dialog::RemoveMod { id: mod_id, name, .. } => {
                let button = format!("Remove on {host}");
                let why = self.client_why("modRemove");
                let pressed = question(
                    ctx,
                    &format!("Remove {name} from {server} on {host}?"),
                    |_| {},
                    &[(button.as_str(), Look::Danger, why.as_deref())],
                );
                if pressed == Some(1) {
                    sends.push((now, Built::mods_remove(&id, &server, *mod_id, name)));
                }
                pressed
            }
            Dialog::ResetPage { group, .. } => {
                let text = self.reset_page_text(now, *group);
                let pressed = question(
                    ctx,
                    &format!("Reset this page of {server}'s game settings?"),
                    |ui| drop(ui.label(format!("{text} Nothing changes on {host} until you save."))),
                    &[("Reset", Look::Danger, None)],
                );
                if pressed == Some(1) {
                    let group = *group;
                    self.reset_page(now, group);
                }
                pressed
            }
            Dialog::ConfirmPreset { which, review, .. } => {
                let which = *which;
                let why = review.empty().then_some("Select at least one rate.");
                let pressed = question(
                    ctx,
                    &format!("Use the {} rates on {server}?", super::super::game_settings::preset_name(which)),
                    |ui| {
                        ui.label(super::super::game_settings::preset_help(which));
                        ui.label(format!("They are sent once you save to {host}."));
                        review.show(ui);
                    },
                    &[("Use them", Look::Primary, why)],
                );
                if pressed == Some(1) {
                    self.apply_reviewed_preset(now, which, review);
                }
                pressed
            }
            Dialog::CleanMods(_) | Dialog::ResetMods { .. } | Dialog::RemoveMods(_) | Dialog::UndoRestore { .. } => {
                let (title, built, look) = files_question.clone().expect("worked out above");
                let button = if built.preview.is_some() {
                    format!("Preview on {host}")
                } else {
                    format!("Remove all on {host}")
                };
                let why = self.client_why(built.operation);
                let pressed = question(
                    ctx,
                    &title,
                    |ui| {
                        if built.preview.is_some() {
                            ui.label("The host says what it would delete before anything is done.");
                        }
                    },
                    &[(button.as_str(), look, why.as_deref())],
                );
                if pressed == Some(1) {
                    sends.push((now, built));
                }
                pressed
            }
            _ => Some(0),
        };
        match pressed {
            Some(_) => {
                self.forget_question();
                for (at, built) in sends {
                    self.client_send(Some(at), built);
                }
                for (at, act) in acts {
                    self.client_act(Some(at), act);
                }
                self.read_player_lists_soon(&id);
            }
            None => self.dialog = Some(dialog),
        }
    }

    // -------------------------------------------------------------------------------------------------------
    // Backups

    /// The World backups tab on a host's screens: the host's own list, a backup now, a restore of any part of a
    /// backup that the host previews first, undoing the last restore, and finding a player's files.
    /// The Player profiles (`player`) or Settings files tab on a host's screens: the host's own list, a restore or
    /// delete the host previews first, and on the settings tab a backup now.
    pub(in crate::ui) fn client_side_backups(&mut self, ui: &mut Ui, index: usize, player: bool) {
        let Some((id, name)) = self.named(index) else { return };
        let stopped = self.engine.state_of(index) == Some(State::Stopped);
        let (operation, rest) = if player {
            ("playerBackups", "backups/players")
        } else {
            ("settingsBackups", "backups/settings")
        };
        if let Some(why) = self.client_why(operation) {
            banner(ui, MUTED, &why, None);
            return;
        }
        let Some(link) = self.client.as_mut() else { return };
        let key = format!("{operation}:{id}");
        link.read_now_and_then(key.clone(), operation, profile_path(&id, rest));
        let fetched = lock(&link.session.view).reads.get(&key).cloned();
        if player {
            card_title(ui, "Player profile backups");
            ui.label(RichText::new("A copy of one player's profile, saved a short while after they join or leave. Restoring puts that one player back as they were; their current profile is saved first.").color(MUTED));
        } else {
            card_title(ui, "Settings file backups");
            ui.label(RichText::new("Zips of Game.ini and GameUserSettings.ini on the host. Restoring puts both files back; the current ones are saved first.").color(MUTED));
            let why = self.client_why("settingsBackupCreate");
            if explained(
                icon_button_if(ui, why.is_none(), icon::BACKUPS, "Back up settings now", Look::Primary),
                why.as_deref(),
            )
            .clicked()
            {
                self.client_send(Some(index), Built::settings_backup(&id, &name));
            }
        }
        let (restore_op, delete_op) = if player {
            ("playerBackupRestore", "playerBackupDelete")
        } else {
            ("settingsBackupRestore", "settingsBackupDelete")
        };
        let restore_why = if stopped {
            self.client_why(restore_op)
        } else {
            Some("Stop the server first".to_owned())
        };
        let delete_why = self.client_why(delete_op);
        let mut chosen: Option<(bool, String)> = None;
        match fetched.map(|f| f.result) {
            None => busy_line(ui, "Reading the host's backups"),
            Some(Err(why)) => drop(banner(ui, BAD, &format!("The host's backups couldn't be read: {why}"), None)),
            Some(Ok(body)) => {
                let Some(backups) = body["backups"].as_array() else {
                    banner(ui, WARN, "The host did not return a backup list.", None);
                    return;
                };
                if backups.is_empty() {
                    let message = if player {
                        "The host listed no player profile backups."
                    } else {
                        "The host listed no settings backups."
                    };
                    ui.label(RichText::new(message).color(MUTED));
                    return;
                }
                let (roomy, gap, room) = host_backup_columns(ui.available_width(), Some(Second::Delete));
                egui::Grid::new(("host-side-backups", &id, player))
                    .num_columns(4)
                    .spacing([gap, 6.0])
                    .striped(true)
                    .show(ui, |ui| {
                        for backup in backups.iter().take(200) {
                            let file = backup["fileName"].as_str().unwrap_or_default();
                            let name = if player {
                                backup["name"].as_str().unwrap_or_default()
                            } else {
                                file
                            };
                            host_backup_labels(ui, room, &backup_time(backup), name, None, false);
                            ui.label(crate::process::format_bytes(backup["sizeBytes"].as_u64().unwrap_or_default()));
                            ui.horizontal(|ui| {
                                if host_restore_button(ui, restore_why.as_deref(), roomy) {
                                    chosen = Some((true, file.to_owned()));
                                }
                                if explained(
                                    ui.add_enabled(delete_why.is_none(), egui::Button::new("Delete...")),
                                    delete_why.as_deref(),
                                )
                                .clicked()
                                {
                                    chosen = Some((false, file.to_owned()));
                                }
                            });
                            ui.end_row();
                        }
                    });
            }
        }
        if let Some((restore, file)) = chosen {
            self.client_send(Some(index), Built::side_backup(&id, &name, player, restore, &file));
        }
    }

    /// App settings' Tools tab on a host's screens: the host's shared download and public address, each change
    /// asked of the host. Going back to earlier settings restarts the Hub, so that stays with the host itself.
    pub(in crate::ui) fn client_tools_tab(&mut self, ui: &mut Ui) {
        let host = self.client_host();
        let Some(link) = self.client.as_mut() else { return };
        let key = "cache".to_owned();
        if link.refusal("cache").is_none() {
            link.read_now_and_then(key.clone(), "cache", "/api/host/1/cache".into());
        }
        let cache = lock(&link.session.view).reads.get(&key).and_then(|f| f.result.clone().ok());
        let version = lock(&link.session.view).app_version.clone();
        section(
            ui,
            "Shared download",
            &format!("{host}'s servers update from this one copy, so the game only downloads once."),
            |ui| {
                match &cache {
                    Some(cache) => {
                        ui.label(cache["status"].as_str().unwrap_or_default());
                        ui.label(RichText::new(cache["path"].as_str().unwrap_or_default()).color(MUTED));
                    }
                    None => busy_line(ui, "Reading it from the host"),
                }
                ui.horizontal(|ui| {
                    let why = self.client_why("cacheValidate");
                    if explained(
                        icon_button_if(ui, why.is_none(), icon::CHECK_FILES, "Check its files", Look::Plain),
                        why.as_deref(),
                    )
                    .clicked()
                    {
                        self.client_send(
                            None,
                            Built::new(
                                "cacheValidate",
                                "Check the shared download's files".into(),
                                "/api/host/1/cache/validate".into(),
                                json!({}),
                            ),
                        );
                    }
                    let working = cache.as_ref().is_some_and(|c| c["working"] == true);
                    let why = self.client_why("cacheStop");
                    if working && explained(ui.add_enabled(why.is_none(), egui::Button::new("Stop")), why.as_deref()).clicked() {
                        self.client_send(
                            None,
                            Built::new(
                                "cacheStop",
                                "Stop the shared download's work".into(),
                                "/api/host/1/cache/stop".into(),
                                json!({}),
                            ),
                        );
                    }
                    let why = self.client_why("cacheDelete");
                    if explained(ui.add_enabled(why.is_none(), styled("Delete it", Look::Danger)), why.as_deref()).clicked() {
                        let built = Built::planned(
                            "cacheDelete",
                            "Delete the shared download".into(),
                            "/api/host/1/cache/delete".into(),
                            json!({}),
                            "Delete",
                        );
                        self.client_send(None, built);
                    }
                });
            },
        );
        let facts = self.client_host_facts(false).unwrap_or_default();
        section(ui, "Network", "", |ui| {
            let hide = self.engine.config().hide_public_ip;
            let ip = facts
                .public
                .as_deref()
                .map_or_else(|| "Not known yet".to_owned(), |ip| crate::net::shown_ip(ip, hide));
            ui.label(format!("{host}'s public address: {ip}"));
            let why = self.client_why("publicAddressRefresh");
            if explained(
                icon_button_if(ui, why.is_none(), icon::REFRESH, "Refresh", Look::Plain),
                why.as_deref(),
            )
            .clicked()
            {
                self.client_send(
                    None,
                    Built::new(
                        "publicAddressRefresh",
                        "Look the public address up again".into(),
                        "/api/host/1/public-address/refresh".into(),
                        json!({}),
                    ),
                );
                self.client_host_facts(true);
            }
            self.address_switch_button(ui);
        });
        let history = self.client.as_mut().and_then(|link| {
            link.refusal("settingsHistory").is_none().then(|| {
                link.read_now_and_then("settings-history".into(), "settingsHistory", "/api/host/1/settings/history".into());
                lock(&link.session.view)
                    .reads
                    .get("settings-history")
                    .and_then(|f| f.result.clone().ok())
            })
        });
        section(
            ui,
            "Earlier settings",
            &format!("Copies of {host}'s Hub settings. A copy is put in place when {host}'s Hub service next starts."),
            |ui| {
                let why = self.client_why("settingsHistoryRestore");
                let copies = history.flatten().map(|h| h["copies"].as_array().cloned().unwrap_or_default());
                match copies {
                    None => drop(ui.label(RichText::new(why.clone().unwrap_or_else(|| "Reading them from the host".into())).color(MUTED))),
                    Some(copies) if copies.is_empty() => drop(ui.label(RichText::new("No earlier copies yet.").color(MUTED))),
                    Some(copies) => {
                        for copy in copies.iter().take(30) {
                            ui.horizontal(|ui| {
                                let file = copy["fileName"].as_str().unwrap_or_default();
                                let when = backup_time(copy);
                                ui.label(&when);
                                ui.label(
                                    RichText::new(plural(copy["servers"].as_u64().unwrap_or_default() as usize, "server")).color(MUTED),
                                );
                                if explained(
                                    ui.add_enabled(why.is_none(), egui::Button::new("Go back to this...")),
                                    why.as_deref(),
                                )
                                .clicked()
                                {
                                    let built = Built::planned(
                                        "settingsHistoryRestore",
                                        format!("Go back to the settings of {}", if when.is_empty() { file } else { &when }),
                                        "/api/host/1/settings/history/restore".into(),
                                        json!({"fileName": file}),
                                        "Go back",
                                    );
                                    self.client_send(None, built);
                                }
                            });
                        }
                    }
                }
            },
        );
        section(ui, "About", "", |ui| {
            ui.label(format!(
                "Ark Server Hub {} on {host}; this window is {}",
                if version.is_empty() { "?" } else { &version },
                env!("CARGO_PKG_VERSION")
            ));
        });
    }

    fn empty_host_backups(&mut self, ui: &mut Ui, id: &str, state: State, body: &Value, at: Instant) {
        // Old hosts can't distinguish an empty directory from a failed read.
        if self.client_why("backups").is_some() || at.elapsed() > READ_AGAIN * 2 {
            ui.label(RichText::new("Waiting for an updated backup list from the host.").color(MUTED));
            return;
        }
        let settings = self.link().and_then(|link| link.host_copy.get(id));
        let configured = settings.is_some_and(|server| !server.folder.trim().is_empty());
        let can_edit = self.client_why("profileEdit").is_none() && configured;
        if body["listingComplete"] == false {
            if can_edit {
                self.backup_shortcuts(ui, false);
            }
            return;
        }
        if body["backupBusy"] == true {
            busy_line(ui, "The host is backing up or restoring this server");
            return;
        }
        if body["listingComplete"] != true || body["backupBusy"] != false || !configured {
            ui.label(RichText::new("The host listed no world backups.").color(MUTED));
            return;
        }
        let ready = backup_granted(body, "create")
            && self.client_why_for("backupCreate", id).is_none()
            && crate::ui::backups::backup_wait(Some(state)).is_none();
        let period = self.link().and_then(|link| {
            let view = lock(&link.session.view);
            view.settings.get(id)?["settings"]["backups"]["backup_minutes"].as_u64()?;
            settings.map(Server::backup_period)
        });
        card(ui, |ui| {
            if ready && ui.available_width() >= 600.0 {
                Art::WorldBackup.beside(ui, 72.0);
            }
            card_title(ui, "World backups");
            let hint = if ready {
                "No world backups yet. Choose Back up now for a one-time copy."
            } else {
                "No world backups yet."
            };
            ui.label(RichText::new(hint).color(MUTED));
            if let Some(minutes) = period {
                ui.label(format!(
                    "Automatic backups run every {minutes} minutes while the server is running."
                ));
            }
            if can_edit {
                self.backup_shortcuts(ui, true);
            }
        });
    }

    /// Why no backup of the server `id` can be restored now. `granted` is what the host said with its list.
    fn client_restore_why(&self, id: &str, granted: bool, stopped: bool) -> Option<String> {
        if let Some(why) = self.client_why_for("backupRestore", id) {
            return Some(why);
        }
        if !granted {
            // With Control of the server, only the host's switch for risky actions is left to keep it.
            let risky = self.link().is_some_and(|link| lock(&link.session.view).tool_access(id).is_some());
            let why = if risky {
                remote_host::RISKY_OFF
            } else {
                "This access key can't restore backups on this server."
            };
            return Some(why.to_owned());
        }
        (!stopped).then(|| "Stop the server first".to_owned())
    }

    pub(in crate::ui) fn client_backups(&mut self, ui: &mut Ui, index: usize) {
        let Some((id, state)) = self.named(index).map(|(id, _)| id).zip(self.engine.state_of(index)) else {
            return;
        };
        let Some(link) = self.client.as_mut() else { return };
        let key = format!("backups:{id}");
        link.read_now_and_then(key.clone(), "backups", profile_path(&id, "backups"));
        let fetched = lock(&link.session.view).reads.get(&key).cloned();
        let stopped = state == State::Stopped;
        let allowed = |grant| {
            fetched
                .as_ref()
                .and_then(|f| f.result.as_ref().ok())
                .is_none_or(|body| backup_granted(body, grant))
        };
        let restore_why = self.client_restore_why(&id, allowed("restore"), stopped);
        ui.horizontal(|ui| {
            let why = self
                .client_why_for("backupCreate", &id)
                .or_else(|| (!allowed("create")).then(|| "This key cannot create backups on this server.".to_owned()));
            let backup = icon_button_if(ui, why.is_none(), icon::BACKUPS, "Back up now", Look::Primary);
            if explained(backup, why.as_deref()).clicked() {
                self.client_act(Some(index), Act::Backup);
            }
            self.restore_player_button(ui);
            let can_undo = fetched
                .as_ref()
                .and_then(|f| f.result.as_ref().ok())
                .is_some_and(|body| body["canUndoRestore"] == true && backup_granted(body, "restore"));
            if can_undo {
                let why = if stopped {
                    self.client_why_for("backupUndoRestore", &id)
                } else {
                    Some("Stop the server first".to_owned())
                };
                if explained(
                    icon_button_if(ui, why.is_none(), icon::BACKUP_RESTORE, "Undo last restore...", Look::Plain),
                    why.as_deref(),
                )
                .clicked()
                {
                    self.dialog = Some(Dialog::UndoRestore {
                        index,
                        endpoint: id.clone(),
                    });
                }
            }
        });
        let waiting = fetched.as_ref().and_then(|f| f.result.as_ref().ok());
        if waiting.is_some_and(|body| body["backupWaiting"] == true) {
            const WAITS: &str = "This server's backup starts when the ones being made have finished.";
            // A host from before it could be cancelled from here only says so.
            if self.link().is_some_and(|link| lock(&link.session.view).knows("backupCancel")) {
                let why = self
                    .client_why_for("backupCancel", &id)
                    .or_else(|| (!allowed("create")).then(|| "This key cannot cancel backups on this server.".to_owned()));
                ui.horizontal_wrapped(|ui| {
                    crate::ui::theme::busy(ui);
                    ui.label(WAITS);
                    let cancel = ui.add_enabled(why.is_none(), egui::Button::new("Cancel backup"));
                    if explained(cancel, why.as_deref()).clicked() {
                        if let Some((id, name)) = self.named(index) {
                            self.client_send(Some(index), Built::cancel_backup(&id, &name));
                        }
                    }
                });
            } else {
                busy_line(ui, WAITS);
            }
        }
        // Only the Windows app has Remote copies.
        let there = self.link().and_then(|link| {
            let windows = lock(&link.session.view).os == "windows";
            windows.then(|| link.host_name())
        });
        let there = there.as_deref().unwrap_or("a Windows PC with Ark Server Hub");
        ui.label(
            RichText::new(format!("To manage copies on S3 or a network share, open Remote copies on {there}."))
                .small()
                .color(MUTED),
        );
        if let Some(link) = self.client.as_mut() {
            download::panel(link, ui, &id, fetched.as_ref());
        }
        self.client_backup_search(ui, &id, restore_why.as_deref());
        let test_host = self
            .client
            .as_mut()
            .and_then(|link| archive_test::panel(link, ui, &id, fetched.as_ref()));
        let testing = self
            .client
            .as_ref()
            .is_some_and(|link| link.pages.archive_test.as_ref().is_some_and(|test| !test.done));
        let mut test_file = None;
        let hidden = |link: &ClientLink| lock(&link.session.view).access_refusal("backups", &id).is_some();
        if self.link().is_some_and(hidden) {
            ui.label(RichText::new(HIDDEN_READ).color(MUTED));
            return;
        }
        // One that failed listed nothing, and says so below.
        if let Some(at) = fetched.as_ref().filter(|f| f.result.is_ok()).map(|f| f.at) {
            ui.label(
                RichText::new(format!("Listed by the host {} ago", remote_host::ago(at.elapsed())))
                    .small()
                    .color(MUTED),
            );
        }
        let mut chosen = None;
        if let Some(fetched) = fetched {
            let at = fetched.at;
            match fetched.result {
                Err(why) => drop(banner(ui, BAD, &format!("The host's backups couldn't be read: {why}"), None)),
                Ok(body) => {
                    if !body["backups"].is_array() {
                        banner(ui, WARN, "The host did not return a backup list.", None);
                        return;
                    }
                    if body["listingComplete"] == false {
                        banner(
                            ui,
                            WARN,
                            "The host could not read all world backups. Check the backup folder.",
                            None,
                        );
                    }
                    let rows: std::sync::Arc<[BackupRow]> = if let Some(link) = self.client.as_mut() {
                        let hit = link
                            .pages
                            .backups_cache
                            .as_ref()
                            .is_some_and(|(cached_id, cached_at, _)| cached_id == &id && *cached_at == at);
                        if !hit {
                            let parsed: std::sync::Arc<[BackupRow]> = body["backups"]
                                .as_array()
                                .map(Vec::as_slice)
                                .unwrap_or_default()
                                .iter()
                                .map(|backup| BackupRow {
                                    when: backup_time(backup),
                                    label: match backup["keptFor"].as_str() {
                                        _ if backup["kind"] == "manual" => Some(("Manual", ACCENT)),
                                        Some("world_shrank") => Some(kept_label(KeptFor::BeforeLoss)),
                                        Some("after_world_shrank") => Some(kept_label(KeptFor::AfterLoss)),
                                        Some("before_update") => Some(kept_label(KeptFor::BeforeUpdate)),
                                        _ => None,
                                    },
                                    file: backup["fileName"].as_str().unwrap_or_default().to_owned(),
                                    size: crate::process::format_bytes(backup["sizeBytes"].as_u64().unwrap_or_default()),
                                    testable: archive_test::eligible(backup),
                                })
                                .collect();
                            link.pages.backups_cache = Some((id.clone(), at, parsed));
                        }
                        link.pages
                            .backups_cache
                            .as_ref()
                            .map_or_else(|| std::sync::Arc::from([]), |(_, _, r)| std::sync::Arc::clone(r))
                    } else {
                        std::sync::Arc::from([])
                    };
                    if rows.is_empty() {
                        self.empty_host_backups(ui, &id, state, &body, at);
                    } else {
                        if test_host.is_none() {
                            ui.label(
                                RichText::new("Host testing is unavailable. To check a local copy, open Test a download.").color(MUTED),
                            );
                        }
                        let second = test_host.is_some().then_some(Second::Test);
                        let room = host_backup_columns(ui.available_width(), second).2;
                        let kept = |row: &BackupRow| row.label.is_some_and(|(words, _)| words != "Manual");
                        let below = host_backup_widths(room)[1] < KEPT_ROOM && rows.iter().any(kept);
                        // Every row is as high as the highest, as the list draws only those in sight.
                        let cell = ui.spacing().interact_size.y.max(BUTTON_HEIGHT) + if below { KEPT_LINE } else { 0.0 };
                        let row_height = cell + 4.0;
                        egui::ScrollArea::vertical()
                            .id_salt(("host-backups", &id))
                            .auto_shrink(false)
                            .show_rows(ui, row_height, rows.len(), |ui, range| {
                                // Measure inside the scroller so its scrollbar doesn't take space from Restore.
                                let (roomy, gap, room) = host_backup_columns(ui.available_width(), second);
                                egui::Grid::new(("host-backups-grid", &id))
                                    .num_columns(if test_host.is_some() { 5 } else { 4 })
                                    .spacing([gap, 4.0])
                                    .min_row_height(cell)
                                    .striped(true)
                                    .show(ui, |ui| {
                                        for backup in &rows[range] {
                                            host_backup_labels(ui, room, &backup.when, &backup.file, backup.label, below);
                                            ui.label(backup.size.as_str());
                                            if test_host.is_some() {
                                                let why = if testing {
                                                    Some("Wait for the current test to finish or cancel it.")
                                                } else if !backup.testable {
                                                    Some("Choose a complete world backup tagged for this server.")
                                                } else {
                                                    None
                                                };
                                                let button = ui.add_enabled(why.is_none(), styled("Test", Look::Plain));
                                                if explained(button, why)
                                                    .on_hover_text("Check this archive on the host without restoring it.")
                                                    .clicked()
                                                {
                                                    test_file = Some(backup.file.clone());
                                                }
                                            }
                                            if host_restore_button(ui, restore_why.as_deref(), roomy) {
                                                chosen = Some(backup.file.clone());
                                            }
                                            ui.end_row();
                                        }
                                    });
                            });
                    }
                }
            }
        } else if let Some(why) = self.client_why_for("backups", &id) {
            banner(ui, MUTED, &why, None);
        } else {
            busy_line(ui, "Reading the host's backups");
        }
        if let (Some(link), Some(host), Some(file)) = (self.client.as_mut(), test_host, test_file) {
            archive_test::start(link, host, id.clone(), file);
            ui.ctx().request_repaint();
        }
        if let Some(backup) = chosen {
            self.client_ask_open(Ask::Restore {
                id,
                backup,
                scope: 0,
                one: String::new(),
            });
        }
    }

    /// Looks for these words in the host's backups once its Backups page shows.
    pub(in crate::ui) fn client_search_backups_for(&mut self, words: &str) {
        let Some(link) = self.client.as_mut() else { return };
        link.pages.search = words.to_owned();
        link.pages.search_now = true;
    }

    /// Finds a player's or tribe's files in the host's backups, each with a restore of just that file.
    fn client_backup_search(&mut self, ui: &mut Ui, id: &str, restore_why: Option<&str>) {
        let why = self.client_why_for("backupPlayerSearch", id);
        let Some(link) = self.client.as_mut() else { return };
        let mut search = std::mem::take(&mut link.pages.search_now) && why.is_none() && !link.pages.search.trim().is_empty();
        ui.horizontal(|ui| {
            let typed = ui.add_enabled(
                why.is_none(),
                search_field(&mut link.pages.search)
                    .hint_text("Find a player or tribe in the backups")
                    .desired_width(280.0),
            );
            let enter = typed.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let empty = link.pages.search.trim().is_empty();
            search |= explained(
                icon_button_if(ui, why.is_none() && !empty, icon::SEARCH, "Find", Look::Plain),
                why.as_deref(),
            )
            .clicked()
                || (enter && !empty && why.is_none());
        });
        if search {
            if let Some(old) = link.pages.searched.take() {
                lock(&link.session.view).reads.remove(&old);
            }
            link.pages.searches += 1;
            let key = format!("search:{id}:{}", link.pages.searches);
            link.session.send(Command::Preview {
                key: key.clone(),
                operation: "backupPlayerSearch",
                path: profile_path(id, "backups/player-search"),
                body: json!({"query": link.pages.search.trim()}),
            });
            link.pages.searched = Some(key);
        }
        let Some(key) = link.pages.searched.clone().filter(|key| key.starts_with(&format!("search:{id}:"))) else {
            return;
        };
        let found = lock(&link.session.view).reads.get(&key).cloned();
        let mut chosen = None;
        match found.map(|f| f.result) {
            None => busy_line(ui, "Looking through the host's backups"),
            Some(Err(why)) => drop(banner(ui, BAD, &format!("The host couldn't search its backups: {why}"), None)),
            Some(Ok(body)) => {
                let results = body["results"].as_array().cloned().unwrap_or_default();
                let notes = crate::host_client::SearchNotes::of(&body, "Nothing matches in the host's backups.");
                if let Some(text) = notes.folder {
                    banner(ui, WARN, text, None);
                }
                if let Some(text) = notes.nobody {
                    ui.label(RichText::new(text).color(MUTED));
                }
                if let Some(text) = notes.unreadable {
                    ui.label(RichText::new(text).color(WARN));
                }
                for result in results.iter().take(50) {
                    ui.horizontal_wrapped(|ui| {
                        let backup = result["backupFileName"].as_str().unwrap_or_default();
                        let file = result["file"].as_str().unwrap_or_default();
                        ui.label(format!("{} in {backup}: {file}", result["who"].as_str().unwrap_or_default()));
                        if explained(
                            icon_button_if(ui, restore_why.is_none(), icon::BACKUP_RESTORE, "Restore this file...", Look::Plain),
                            restore_why,
                        )
                        .clicked()
                        {
                            chosen = Some((backup.to_owned(), file.to_owned()));
                        }
                    });
                }
            }
        }
        if let Some((backup, file)) = chosen {
            let one = RESTORE_SCOPES.iter().position(|(name, _)| *name == "one").unwrap_or_default();
            self.client_ask_open(Ask::Restore {
                id: id.to_owned(),
                backup,
                scope: one,
                one: file,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{live_host, sent, OPERATIONS};
    use super::*;
    use crate::remote_host::{CommandRecord, Fetched};

    fn with(extra: &[&'static str]) -> Vec<&'static str> {
        OPERATIONS.iter().copied().chain(extra.iter().copied()).collect()
    }

    fn calls(commands: &std::sync::mpsc::Receiver<Command>) -> Vec<(&'static str, String, Value)> {
        sent(commands)
            .into_iter()
            .filter_map(|c| match c {
                Command::Call(call) => Some((call.operation, call.path, call.body)),
                Command::Preview { operation, path, body, .. } => Some((operation, path, body)),
                _ => None,
            })
            .collect()
    }

    fn answer(app: &App, key: &str, body: Value) {
        lock(&app.client.as_ref().unwrap().session.view).reads.insert(
            key.to_owned(),
            Fetched {
                at: Instant::now(),
                result: Ok(body),
            },
        );
    }

    #[test]
    fn backup_controls_respect_the_authorized_listing_and_support_older_hosts() {
        assert!(backup_granted(&json!({}), "verify"));
        let limited = json!({"backupGrants":{"list":true,"verify":true,"restore":false,"create":"true"}});
        assert!(backup_granted(&limited, "verify"));
        for verb in ["create", "restore", "wipe", "prune"] {
            assert!(!backup_granted(&limited, verb));
        }
        assert!(!backup_granted(&json!({"backupGrants":null}), "verify"));
    }

    #[test]
    fn a_restore_says_what_is_off_on_the_server_pc() {
        let (app, _commands) = live_host(OPERATIONS, json!({}));
        let why = |granted, stopped| app.client_restore_why("one", granted, stopped);
        assert_eq!(
            why(false, true).as_deref(),
            Some("This access key can't restore backups on this server.")
        );
        assert_eq!(why(true, false).as_deref(), Some("Stop the server first"));
        assert_eq!(why(true, true), None);
        let set = |access: u8| {
            let mut view = lock(&app.client.as_ref().unwrap().session.view);
            view.tool_controls = true;
            view.settings.get_mut("one").unwrap()["settings"]["identity_and_network"]["tool_access"] = json!(access);
        };
        for (access, granted, said) in [
            (0, true, Some(remote_host::HIDDEN_SERVER)),
            (1, false, Some(remote_host::NEEDS_CONTROL)),
            (2, false, Some(remote_host::RISKY_OFF)),
            (2, true, None),
        ] {
            set(access);
            assert_eq!(why(granted, true).as_deref(), said, "{access} {granted}");
        }
    }

    #[test]
    fn times_from_the_host_show_in_this_pcs_time_and_a_backup_made_by_hand_says_so() {
        use crate::ui::tests::draw_headless;
        let (mut app, _commands) = live_host(&with(&["settingsBackups"]), json!({}));
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let (utc, other) = ("2026-09-30T23:59:58Z", "2026-10-02T11:00:00Z");
        let here = |utc: &str| {
            when_text(
                chrono::DateTime::parse_from_rfc3339(utc)
                    .ok()
                    .map(|at| at.with_timezone(&chrono::Local)),
            )
        };
        let rows = json!({"hostId":"stub-host","profileId":"one","backups": [
            {"fileName": "a.zip", "utc": utc, "sizeBytes": 5, "kind": "manual"},
            {"fileName": "b.zip", "utc": other, "sizeBytes": 5, "kind": "timed"},
        ]});
        answer(&app, "settingsBackups:one", rows.clone());
        answer(&app, "backups:one", rows);
        for (side, by_hand) in [(false, 1), (true, 0)] {
            let mut draw = |ui: &mut Ui| {
                if side {
                    app.client_side_backups(ui, 0, false);
                } else {
                    app.client_backups(ui, 0);
                }
            };
            let text = draw_headless(&ctx, egui::vec2(1200.0, 620.0), Vec::new(), &mut draw).text;
            assert!(
                !text.contains(utc) && text.contains(&here(utc)) && text.contains(&here(other)),
                "{text}"
            );
            assert_eq!(text.matches("Manual").count(), by_hand, "{text}");
        }
        let lines = crate::ui::client::plan_lines(&json!({"utc": utc, "file": "a.zip"}));
        assert!(lines.contains(&format!("Utc: {}", here(utc))), "{lines:?}");
        assert_eq!(backup_time(&json!({"utc": "yesterday"})), "yesterday");
    }

    #[test]
    fn a_search_of_the_hosts_backups_never_calls_a_folder_it_could_not_read_empty() {
        use crate::ui::tests::draw_headless;
        let (mut app, _commands) = live_host(&with(&["backupPlayerSearch"]), json!({}));
        let ctx = egui::Context::default();
        answer(&app, "backups:one", json!({"backups": []}));
        app.client.as_mut().unwrap().pages.searched = Some("search:one:1".into());
        let hit = json!([{"backupFileName": "a.zip", "file": "1.arkprofile", "who": "Rex"}]);
        let old = "Nothing matches in the host's backups.";
        let closed = "The backup folder on the server PC can't be opened, so no backup was searched.";
        let partly = "Part of the backup folder on the server PC couldn't be read, so some backups weren't searched.";
        let (nobody, unsure) = (
            "No backup has anyone by that name or ID. Names only work for players the Hub has seen join, so try the ID.",
            "No backup that could be read has anyone by that name or ID. Names only work for players the Hub has seen join, so try the ID.",
        );
        let (none, unread) = ("This server has no backups yet.", "2 backups couldn't be read.");
        let every = [old, closed, partly, nobody, unsure, none, unread, "Rex in a.zip"];
        for (body, said) in [
            (json!({"results": []}), vec![old]),
            (json!({"results": [], "folder": "said by a newer host"}), vec![old]),
            (json!({"results": hit}), vec!["Rex in a.zip"]),
            (json!({"results": [], "folder": "whole"}), vec![nobody]),
            (json!({"results": [], "folder": "none"}), vec![none]),
            (json!({"results": [], "folder": "closed"}), vec![closed]),
            (json!({"results": [], "folder": "partly"}), vec![partly, unsure]),
            (json!({"results": hit, "folder": "partly"}), vec![partly, "Rex in a.zip"]),
            (json!({"results": [], "unreadableArchives": 2}), vec![old, unread]),
            (
                json!({"results": [], "folder": "whole", "unreadableArchives": 2}),
                vec![unsure, unread],
            ),
            (
                json!({"results": hit, "folder": "whole", "unreadableArchives": 2}),
                vec!["Rex in a.zip", unread],
            ),
        ] {
            answer(&app, "search:one:1", body.clone());
            let drawn = draw_headless(&ctx, egui::vec2(900.0, 900.0), vec![], &mut |ui| app.client_backups(ui, 0));
            for text in every {
                assert_eq!(drawn.text.contains(text), said.contains(&text), "{body} {text}: {}", drawn.text);
            }
            assert!(!drawn.text.contains("Choose backup folder"), "it is on the server PC");
        }
    }

    #[test]
    fn a_failed_backup_listing_does_not_say_when_it_was_listed() {
        use crate::ui::tests::draw_headless;
        let (mut app, _commands) = live_host(OPERATIONS, json!({}));
        let ctx = egui::Context::default();
        for (result, listed) in [(Ok(json!({"backups": []})), true), (Err("No answer".to_owned()), false)] {
            let at = Instant::now();
            lock(&app.client.as_ref().unwrap().session.view)
                .reads
                .insert("backups:one".into(), remote_host::Fetched { at, result });
            let drawn = draw_headless(&ctx, egui::vec2(900.0, 620.0), vec![], &mut |ui| app.client_backups(ui, 0));
            assert_eq!(drawn.text.contains("Listed by the host"), listed, "{}", drawn.text);
        }
    }

    /// Nothing is read from a host that is away, so its page would say it is reading for as long as that lasts.
    #[test]
    fn backups_never_listed_say_why_while_the_host_is_away() {
        use crate::ui::tests::draw_headless;
        let (mut app, _commands) = live_host(OPERATIONS, json!({}));
        let ctx = egui::Context::default();
        for away in [false, true] {
            if away {
                lock(&app.client.as_ref().unwrap().session.view).machine.conn = remote_host::Conn::Stale { since: Instant::now() };
            }
            let drawn = draw_headless(&ctx, egui::vec2(900.0, 620.0), vec![], &mut |ui| app.client_backups(ui, 0));
            assert_eq!(drawn.text.contains("Reading the host's backups"), !away, "{}", drawn.text);
            assert_eq!(drawn.text.contains("The host stopped answering"), away, "{}", drawn.text);
        }
    }

    #[test]
    fn find_a_player_warns_of_no_server_before_the_first_answers() {
        use crate::ui::tests::draw_headless;
        let (mut app, _commands) = live_host(&with(&["playerHistory", "players"]), json!({}));
        app.tab = 5;
        let ctx = egui::Context::default();
        let drawn = draw_headless(&ctx, egui::vec2(900.0, 620.0), vec![], &mut |ui| app.players_page(ui, 0));
        assert!(drawn.text.contains("Reading player data from"), "{}", drawn.text);
        for early in ["couldn't be read", "didn't answer", "isn't known", "servers from"] {
            assert!(!drawn.text.contains(early), "{early}: {}", drawn.text);
        }
    }

    #[test]
    fn changed_host_listing_cancels_the_known_job_without_restarting_it() {
        use crate::ui::tests::draw_headless;
        let (mut app, commands) = live_host(&with(&["backupTest"]), json!({}));
        let ctx = egui::Context::default();
        let draw = |app: &mut App| {
            draw_headless(&ctx, egui::vec2(900.0, 620.0), vec![], &mut |ui| app.client_backups(ui, 0));
        };
        let mut list = json!({"hostId":"stub-host", "profileId":"one", "backups":[{
            "fileName":"save.zip","owner":"this_server","incomplete":false,"verified":true,
            "utc":"2026-09-30T23:59:58Z","sizeBytes":123
        }]});
        answer(&app, "backups:one", list.clone());
        archive_test::start(app.client.as_mut().unwrap(), "stub-host".into(), "one".into(), "save.zip".into());
        draw(&mut app);
        let key = sent(&commands)
            .into_iter()
            .find_map(|cmd| match cmd {
                Command::Preview {
                    key,
                    operation: "backupTest",
                    path,
                    body,
                } => {
                    assert_eq!(path, "/api/host/1/profiles/one/backups/test");
                    assert_eq!(body, json!({"hostId":"stub-host","fileName":"save.zip"}));
                    Some(key)
                }
                _ => None,
            })
            .unwrap();
        answer(
            &app,
            &key,
            json!({"hostId":"stub-host","id":"one","profileId":"one","fileName":"save.zip",
            "jobId":"0123456789abcdef","status":"started","verified":false}),
        );
        draw(&mut app);
        {
            let mut view = lock(&app.client.as_ref().unwrap().session.view);
            let at = Instant::now();
            view.interrupted_listing = Some(("backups:one".into(), at));
            view.reads.insert(
                "backups:one".into(),
                remote_host::Fetched {
                    at,
                    result: Err("No answer".into()),
                },
            );
        }
        draw(&mut app);
        assert!(app.client.as_ref().unwrap().pages.archive_test.is_some());
        list["backups"] = json!([]);
        answer(&app, "backups:one", list);
        draw(&mut app);
        draw(&mut app);
        assert!(app.client.as_ref().unwrap().pages.archive_test.is_none());
        let tests: Vec<_> = calls(&commands).into_iter().filter(|c| c.0 == "backupTest").collect();
        assert_eq!(tests.len(), 1);
        assert_eq!(
            tests[0].2,
            json!({"hostId":"stub-host","fileName":"save.zip","jobId":"0123456789abcdef","cancel":true})
        );
    }

    #[test]
    fn host_archive_requires_a_complete_idle_fresh_listing() {
        use crate::ui::tests::draw_headless;
        let (mut app, _commands) = live_host(OPERATIONS, json!({}));
        let ctx = egui::Context::default();
        let draw = |app: &mut App, width| {
            draw_headless(&ctx, egui::vec2(width, 620.0), vec![], &mut |ui| {
                app.client_backups(ui, 0);
                crate::ui::illustrations::finish_frame(&ctx);
            })
        };
        let ready = json!({"backups": [], "listingComplete": true, "backupBusy": false});
        answer(&app, "backups:one", ready.clone());
        let page = draw(&mut app, 900.0);
        assert!(page.named("Review backup schedule").is_some());
        assert!(Art::WorldBackup.cached(&ctx).is_some());
        assert!(draw(&mut app, 490.0).named("Choose backup folder").is_some());
        assert!(Art::WorldBackup.cached(&ctx).is_none());
        for body in [
            json!({"backups": []}),
            json!({"backups": [], "listingComplete": true, "backupBusy": true}),
            json!({"backups": [], "listingComplete": false, "backupBusy": false}),
            json!({"listingComplete": true, "backupBusy": false}),
        ] {
            answer(&app, "backups:one", body);
            assert!(draw(&mut app, 900.0).named("Review backup schedule").is_none());
            assert!(Art::WorldBackup.cached(&ctx).is_none());
        }
        answer(&app, "backups:one", ready);
        let view = app.client.as_ref().unwrap().session.view.clone();
        lock(&view).reads.get_mut("backups:one").unwrap().at = Instant::now() - READ_AGAIN * 3;
        draw(&mut app, 900.0);
        assert!(Art::WorldBackup.cached(&ctx).is_none());
    }

    #[test]
    fn long_host_backup_names_leave_actions_visible_at_both_widths() {
        use crate::ui::tests::draw_headless;
        let (mut app, _commands) = live_host(
            &with(&["settingsBackups", "settingsBackupDelete", "settingsBackupRestore", "backupTest"]),
            json!({}),
        );
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let rows = json!({"hostId":"stub-host","profileId":"one","backups": [{
            "fileName": format!("{}.zip", "Long_Backup_Name_".repeat(20)),
            "owner": "this_server", "incomplete": false, "verified": true,
            "utc": "2026-09-30T23:59:58.999999Z",
            "sizeBytes": 100_000_000_000_u64
        }]});
        answer(&app, "settingsBackups:one", rows.clone());
        answer(&app, "backups:one", rows);
        for side in [false, true] {
            for width in [490.0, 900.0] {
                let size = egui::vec2(width, 620.0);
                let mut draw = |ui: &mut Ui| {
                    if side {
                        app.client_side_backups(ui, 0, false);
                    } else {
                        app.client_backups(ui, 0);
                    }
                };
                draw_headless(&ctx, size, Vec::new(), &mut draw);
                let page = draw_headless(&ctx, size, Vec::new(), &mut draw);
                let restore = page.named("Restore...").unwrap();
                assert!(restore.2, "the host reports a running server");
                assert!(restore.3.unwrap().right() <= width);
                if side {
                    let delete = page.named("Delete...").unwrap().3.unwrap();
                    assert!(restore.3.unwrap().right() <= delete.left() && delete.right() <= width);
                } else {
                    let test = page.named("Test").unwrap();
                    assert!(!test.2, "read-only tests can run while the server is online");
                    assert!(test.3.unwrap().right() <= restore.3.unwrap().left());
                }
            }
        }
    }

    #[test]
    fn copying_admins_checks_the_source_and_keeps_the_original_destination_revision() {
        use crate::ui::tests::{click_named, draw_headless, TALL};
        let (mut app, commands) = live_host(&with(&["adminsEdit"]), json!({}));
        let ctx = egui::Context::default();
        let view = app.client.as_ref().unwrap().session.view.clone();
        let open = |app: &mut App| {
            app.dialog = Some(Dialog::CopyToAll {
                index: 0,
                what: "Admin list",
                copy: |_, _| unreachable!(),
                targets: vec![(1, "Ragnarok".into(), true)],
                link: false,
            });
            for _ in 0..3 {
                draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.client_dialog(ui.ctx()));
            }
        };
        open(&mut app);
        assert!(app.dialog.is_none(), "missing data must not become an empty list");
        let player = "a".repeat(32);
        {
            let mut data = lock(&view);
            data.settings.get_mut("one").unwrap()["settings"]["admin_lists"] = json!({"admins":[player]});
            data.settings.get_mut("one").unwrap()["revisions"]["admin_lists"] = json!("source");
            data.settings.insert("two".into(), json!({"revisions":{"admin_lists":"original"}}));
        }
        open(&mut app);
        lock(&view).settings.get_mut("one").unwrap()["revisions"]["admin_lists"] = json!("changed");
        click_named(&ctx, TALL, "Copy on Box", &mut |ui| app.client_dialog(ui.ctx()));
        assert!(calls(&commands).is_empty());
        open(&mut app);
        lock(&view).settings.get_mut("two").unwrap()["revisions"]["admin_lists"] = json!("changed");
        click_named(&ctx, TALL, "Copy on Box", &mut |ui| app.client_dialog(ui.ctx()));
        let sent = calls(&commands);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].2["baseRevision"], "original");
        assert_eq!(sent[0].2["set"], json!([player]));
    }

    #[test]
    fn each_host_player_tab_waits_only_for_its_own_read() {
        use crate::ui::tests::{draw_headless, TALL};
        let (mut app, _commands) = live_host(&with(&["bans", "playerHistory"]), json!({}));
        let ctx = egui::Context::default();
        answer(&app, "bans:one", json!({"profileId":"one", "bans":[]}));
        app.tab = 2;
        assert_eq!(app.client_player_lists(0), None);
        assert!(app.players.can_copy_host_list("one", true));
        assert!(!app.players.can_copy_host_list("one", false));
        app.tab = 3;
        let page = draw_headless(&ctx, TALL, vec![], &mut |ui| app.players_page(ui, 0));
        assert!(page.text.contains("needs a newer Ark Server Hub for this"), "{}", page.text);
        app.tab = 1;
        assert!(app.client_player_lists(0).unwrap().contains("player history"));
        answer(&app, "bans:one", json!({"profileId":"two", "bans":[]}));
        app.players.reload();
        app.client_player_lists(0);
        assert!(!app.players.can_copy_host_list("one", true));
    }

    #[test]
    fn a_read_only_host_whitelist_can_be_browsed_without_edit_controls() {
        use crate::ui::tests::{draw_headless, TALL};
        let (mut app, _commands) = live_host(&with(&["playerWhitelist"]), json!({}));
        let ctx = egui::Context::default();
        let id = "0002aaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        answer(&app, "whitelist:one", json!({"whitelist":[id]}));
        app.tab = 3;
        let page = draw_headless(&ctx, TALL, vec![], &mut |ui| app.players_page(ui, 0));
        assert!(page.text.contains(id) && page.text.contains("read-only"), "{}", page.text);
        assert!(page.named("Add").is_none() && page.named("Remove").is_none());
    }

    #[test]
    fn failed_or_mismatched_history_keeps_the_last_good_list_until_a_valid_reply() {
        let (mut app, _commands) = live_host(&with(&["playerHistory"]), json!({}));
        app.tab = 1;
        let player = json!({"id":"one", "name":"Amy", "firstSeen":null, "lastSeen":null, "sessions":1});
        answer(&app, "history:one", json!({"players":[player]}));
        app.client_player_lists(0);
        let history = app.engine.config().servers[0].history.clone();
        assert_eq!(history.len(), 1);
        {
            let mut view = lock(&app.client.as_ref().unwrap().session.view);
            view.servers[1].name.push_str(" renamed");
            view.generation += 1;
        }
        app.sync_mirror();
        assert!(std::sync::Arc::ptr_eq(&history, &app.engine.config().servers[0].history));
        for result in [
            Err("Timeout".to_string()),
            Ok(json!({})),
            Ok(json!({"players":[{}]})),
            Ok(json!({"profileId":"two", "players":[]})),
        ] {
            lock(&app.client.as_ref().unwrap().session.view).reads.insert(
                "history:one".into(),
                Fetched {
                    at: Instant::now(),
                    result,
                },
            );
            app.players.reload();
            app.client_player_lists(0);
            assert!(app.players.history_error.is_some());
            assert!(std::sync::Arc::ptr_eq(&history, &app.engine.config().servers[0].history));
        }
        answer(&app, "history:one", json!({"profileId":"one","players":[]}));
        app.players.reload();
        app.client_player_lists(0);
        assert!(app.players.history_error.is_none());
        assert!(app.engine.config().servers[0].history.is_empty());
    }

    #[test]
    fn an_incomplete_player_list_cannot_replace_another_servers_list() {
        let (mut app, _commands) = live_host(&with(&["bans", "playerWhitelist", "playerHistory"]), json!({}));
        answer(&app, "bans:one", json!({"bans": []}));
        answer(&app, "whitelist:one", json!({"whitelist": [{"id": "one"}, {}]}));
        app.client_player_lists(0);
        assert!(app.players.can_copy_host_list("one", true), "an explicitly empty list is valid");
        assert!(!app.players.can_copy_host_list("one", false));
        answer(&app, "bans:one", json!({}));
        app.players.reload();
        app.client_player_lists(0);
        assert!(!app.players.can_copy_host_list("one", true));
    }

    #[test]
    fn a_hosts_ban_list_whitelist_and_history_fill_the_players_page_and_changes_go_to_it() {
        let (mut app, commands) = live_host(
            &with(&["bans", "playerWhitelist", "playerWhitelistEdit", "playerHistory"]),
            json!({}),
        );
        answer(&app, "bans:one", json!({"bans": ["0002aaaaaaaaaaaaaaaaaaaaaaaaaaaa"]}));
        answer(&app, "whitelist:one", json!({"whitelist": ["0002bbbbbbbbbbbbbbbbbbbbbbbbbbbb"]}));
        answer(
            &app,
            "history:one",
            json!({"players": [{"id": "0002cccccccccccccccccccccccccccc", "name": "Amy", "firstSeen": "2026-01-01 10:00:00",
                "lastSeen": "2026-02-01 10:00:00", "sessions": 4}]}),
        );
        assert_eq!(app.client_player_lists(0), None, "all three are in");
        assert_eq!(app.players.listed(true), ["0002aaaaaaaaaaaaaaaaaaaaaaaaaaaa"]);
        assert_eq!(app.players.listed(false), ["0002bbbbbbbbbbbbbbbbbbbbbbbbbbbb"]);
        let history = app.engine.config().servers[0].history.clone();
        assert_eq!((history[0].name.as_str(), history[0].sessions), ("Amy", 4));
        let reads: Vec<String> = sent(&commands)
            .into_iter()
            .filter_map(|c| match c {
                Command::Read { path, .. } => Some(path),
                _ => None,
            })
            .collect();
        assert_eq!(
            reads,
            [
                "/api/host/1/profiles/one/bans",
                "/api/host/1/profiles/one/players/whitelist",
                "/api/host/1/profiles/one/players/history"
            ]
        );
        app.client_whitelist(0, &[("0002dddddddddddddddddddddddddddd".into(), true)]);
        assert_eq!(
            calls(&commands),
            [(
                "playerWhitelistEdit",
                "/api/host/1/profiles/one/players/whitelist".to_owned(),
                json!({"add": ["0002dddddddddddddddddddddddddddd"]})
            )]
        );
    }

    fn shown_texts(app: &mut App, ctx: &egui::Context) -> Vec<String> {
        fn texts(shape: &egui::epaint::Shape, into: &mut Vec<String>) {
            match shape {
                egui::epaint::Shape::Text(text) => into.push(text.galley.text().to_owned()),
                egui::epaint::Shape::Vec(shapes) => shapes.iter().for_each(|shape| texts(shape, into)),
                _ => {}
            }
        }
        let mut shown = Vec::new();
        for _ in 0..2 {
            shown.clear();
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| app.client_dialog(ui.ctx()));
            output.textures_delta.clear();
            output.shapes.iter().for_each(|clipped| texts(&clipped.shape, &mut shown));
        }
        shown
    }

    #[test]
    fn cleaning_a_hosts_mods_folder_or_banning_everywhere_is_asked_on_buttons_naming_it() {
        let (mut app, commands) = live_host(&with(&["modClean", "bansEdit"]), json!({}));
        let ctx = egui::Context::default();
        app.dialog = Some(Dialog::CleanMods(0));
        let shown = shown_texts(&mut app, &ctx);
        assert!(
            shown.iter().any(|t| t == "Clean up the mods folder of The Island on Box?"),
            "{shown:?}"
        );
        assert!(shown.iter().any(|t| t == "Preview on Box"), "{shown:?}");
        assert!(matches!(app.dialog, Some(Dialog::CleanMods(0))), "it stays until answered");
        app.dialog = Some(Dialog::ConfirmBan {
            index: 0,
            id: "0002aaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            name: "Amy".into(),
        });
        app.forget_question();
        let shown = shown_texts(&mut app, &ctx);
        assert!(shown.iter().any(|t| t == "Ban on every server on Box"), "{shown:?}");
        assert!(sent(&commands).is_empty(), "nothing is sent until a button is pressed");
    }

    #[test]
    fn closing_a_host_question_does_not_send_a_ban() {
        use crate::ui::tests::{click_named, draw_headless, TALL};
        let (mut app, commands) = live_host(&with(&["bansEdit"]), json!({}));
        let ctx = egui::Context::default();
        app.dialog = Some(Dialog::ConfirmBan {
            index: 0,
            id: "0002aaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            name: "Amy".into(),
        });
        let mut draw = |ui: &mut Ui| app.client_dialog(ui.ctx());
        for _ in 0..3 {
            draw_headless(&ctx, TALL, Vec::new(), &mut draw);
        }
        click_named(&ctx, TALL, "Close", &mut draw);
        assert!(app.dialog.is_none());
        assert!(app.client.as_ref().unwrap().question_about.is_none());
        assert!(sent(&commands).is_empty());
    }

    #[test]
    fn a_change_on_a_hosts_game_settings_page_is_a_draft_for_the_host_and_touches_nothing_here() {
        let (mut app, commands) = live_host(&with(&["iniRead", "iniEdit"]), json!({}));
        app.view = View::Server(0);
        app.page = Page::GameSettings;
        assert_eq!(app.client_page_refusal(0), None, "a host that serves its INI files shows the page");
        let base = "[ServerSettings]\nDifficultyOffset=0.5\n";
        answer(
            &app,
            "ini:one",
            json!({"files": {"GameUserSettings.ini": {"revision": "r1", "content": base}, "Game.ini": {"revision": "g1", "content": ""}}}),
        );
        let ctx = egui::Context::default();
        let draw = |app: &mut App| {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| app.game_settings(ui, 0));
            });
            output.textures_delta.clear();
        };
        draw(&mut app);
        assert!(lock(&app.client.as_ref().unwrap().session.view).drafts.is_empty());
        app.apply_preset(0, 1);
        draw(&mut app);
        let view = lock(&app.client.as_ref().unwrap().session.view);
        let drafted: Vec<&str> = view.drafts.iter().map(|d| d.field.as_str()).collect();
        assert!(!drafted.is_empty(), "the preset's rates wait as INI drafts for the host");
        assert!(view.drafts.iter().all(|d| d.group == remote_host::INI_GROUP));
        drop(view);
        let sent = sent(&commands);
        assert!(
            !sent.iter().any(|c| matches!(c, Command::Call(_) | Command::Save(_))),
            "nothing is saved by itself"
        );
        assert!(sent.iter().any(|c| matches!(c, Command::PersistDrafts)));
        // This PC's copy of the server has nothing waiting to be written to any file.
        let server = app.engine.server(0).unwrap();
        assert!(server.pending_ini.is_empty() && server.pending_files.is_empty());
    }

    #[test]
    fn reset_on_a_hosts_game_settings_page_only_drafts_the_file_without_the_line() {
        use crate::ui::tests::{click_named, draw_headless, TALL};
        let ctx = egui::Context::default();
        let label = crate::catalog::pretty("DifficultyOffset");
        for whole_page in [false, true] {
            let (mut app, commands) = live_host(&with(&["iniRead", "iniEdit"]), json!({}));
            app.view = View::Server(0);
            app.page = Page::GameSettings;
            let base = "[ServerSettings]\nDifficultyOffset=0.5\nMine=1\n";
            answer(
                &app,
                "ini:one",
                json!({"files": {"GameUserSettings.ini": {"revision": "r1", "content": base}, "Game.ini": {"revision": "g1", "content": ""}}}),
            );
            let mut draw = |ui: &mut Ui| app.game_settings(ui, 0);
            draw_headless(&ctx, TALL, Vec::new(), &mut draw);
            if whole_page {
                app.engine.live()[0].state = State::Stopped;
                app.reset_page(0, 0);
                draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.game_settings(ui, 0));
            } else {
                click_named(&ctx, TALL, &format!("Reset {label}"), &mut draw);
            }
            let view = lock(&app.client.as_ref().unwrap().session.view);
            let drafts: Vec<_> = view.drafts.iter().map(|d| (d.field.as_str(), d.value.to_string())).collect();
            assert_eq!(drafts.len(), 1, "{drafts:?}");
            assert!(
                drafts[0].0 == "GameUserSettings.ini" && drafts[0].1.contains("Mine=1"),
                "{drafts:?}"
            );
            assert!(!drafts[0].1.contains("DifficultyOffset"), "{drafts:?}");
            drop(view);
            assert!(
                !sent(&commands).iter().any(|c| matches!(c, Command::Call(_) | Command::Save(_))),
                "nothing is saved by itself"
            );
        }
    }

    #[test]
    fn a_host_without_a_player_history_says_so() {
        let (app, _commands) = live_host(OPERATIONS, json!({}));
        assert!(!app.client_has_history());
    }

    #[test]
    fn a_countdown_is_cancelled_on_the_host_whoever_started_it() {
        let (mut app, commands) = live_host(&with(&["cancelCountdown", "cancelJob"]), json!({}));
        app.client_cancel_countdown(0);
        assert_eq!(
            calls(&commands),
            [("cancelCountdown", "/api/host/1/profiles/one/countdown/cancel".to_owned(), json!({}))]
        );
        // A host without that route can still cancel the stop this window started, by its job.
        let (mut app, commands) = live_host(&with(&["cancelJob"]), json!({}));
        lock(&app.client.as_ref().unwrap().session.view)
            .commands
            .push(CommandRecord::accepted_for_test("one", "stop", "job-7"));
        app.client_cancel_countdown(0);
        assert_eq!(
            calls(&commands),
            [("cancelJob", "/api/host/1/jobs/job-7/cancel".to_owned(), json!({}))]
        );
        // And an update this window started.
        lock(&app.client.as_ref().unwrap().session.view)
            .commands
            .push(CommandRecord::accepted_for_test("two", "update", "job-8"));
        app.client_cancel_update(1);
        assert_eq!(
            calls(&commands),
            [("cancelJob", "/api/host/1/jobs/job-8/cancel".to_owned(), json!({}))]
        );
        // Nothing to go by: nothing is sent, and it says so.
        app.client_cancel_update(0);
        assert!(calls(&commands).is_empty());
        let told: Vec<String> = crate::engine::lock(&app.engine.toasts).iter().map(|t| t.text.clone()).collect();
        assert!(told.iter().any(|t| t.contains("not supported by this host (Box)")), "{told:?}");
    }

    #[test]
    fn moving_removing_restoring_and_cleaning_mods_ask_the_host_for_its_preview_first() {
        let (mut app, commands) = live_host(
            &with(&[
                "profileMove",
                "profileRemove",
                "backupRestore",
                "modClean",
                "modDeleteCache",
                "profileCopy",
            ]),
            json!({}),
        );
        app.client_send(Some(0), Built::move_folder("one", "The Island", "/srv/ark/new"));
        app.client_send(Some(0), Built::remove("one", "The Island", true));
        app.client_send(Some(0), Built::restore("one", "The Island", "b.zip", "players", None));
        app.client_send(
            Some(0),
            Built::restore("one", "The Island", "b.zip", "one", Some("SavedArks/A.arkprofile")),
        );
        app.client_send(Some(0), Built::mod_clean("one", "The Island"));
        app.client_send(Some(0), Built::copy("one", "The Island", "Copy", "/srv/ark/copy", false));
        assert_eq!(
            calls(&commands),
            [
                (
                    "profileMove",
                    "/api/host/1/profiles/one/move/preview".to_owned(),
                    json!({"folder": "/srv/ark/new"})
                ),
                (
                    "profileRemove",
                    "/api/host/1/profiles/one/remove/preview".to_owned(),
                    json!({"deleteFiles": true})
                ),
                (
                    "backupRestore",
                    "/api/host/1/profiles/one/backups/restore/preview".to_owned(),
                    json!({"backupFileName": "b.zip", "scope": "players"})
                ),
                (
                    "backupRestore",
                    "/api/host/1/profiles/one/backups/restore/preview".to_owned(),
                    json!({"backupFileName": "b.zip", "scope": "one", "file": "SavedArks/A.arkprofile"})
                ),
                ("modClean", "/api/host/1/profiles/one/mods/clean/preview".to_owned(), json!({})),
                (
                    "profileCopy",
                    "/api/host/1/profiles/one/copy".to_owned(),
                    json!({"name": "Copy", "folder": "/srv/ark/copy", "withFiles": false})
                ),
            ]
        );
        // The last destructive one waits for the person to confirm what the host's preview names.
        let plan = app.client.as_ref().unwrap().plan.as_ref().expect("asked first");
        assert_eq!(plan.execute, "/api/host/1/profiles/one/mods/clean/execute");
        // Every scope the host's restore preview takes is offered.
        let scopes: Vec<&str> = RESTORE_SCOPES.iter().map(|(name, _)| *name).collect();
        for scope in [
            "everything",
            "world",
            "players",
            "profiles",
            "tribes",
            "tributes",
            "one",
            "settings",
            "cluster",
            "mod_data",
            "server_setup",
        ] {
            assert!(scopes.contains(&scope), "{scope}");
        }
    }

    #[test]
    fn remote_ini_requires_both_files_and_their_revisions_but_accepts_empty_text() {
        let (mut app, _commands) = live_host(&with(&["iniRead"]), json!({}));
        let mut body = json!({"profileId": "one", "files": {"GameUserSettings.ini": {"revision":"r1","content":""}}});
        for invalid in [
            Value::Null,
            json!({"revision":"g1"}),
            json!({"revision":" ","content":""}),
            json!({"content":"abc"}),
        ] {
            body["files"]["Game.ini"] = invalid;
            answer(&app, "ini:one", body.clone());
            assert!(app.client_ini(0).unwrap().is_err());
        }
        body["files"]["Game.ini"] = json!({"revision":"g1","content":""});
        answer(&app, "ini:one", body.clone());
        assert!(app.client_ini(0).unwrap().unwrap().iter().all(|f| f.content.is_empty()));
        body["files"]["GameUserSettings.ini"] = json!({"unavailable":"waitingConflict"});
        answer(&app, "ini:one", body.clone());
        let available = app.client_ini(0).unwrap().unwrap();
        assert_eq!(available.len(), 1);
        assert_eq!(available[0].name, "Game.ini");
        body["profileId"] = json!("two");
        answer(&app, "ini:one", body);
        assert!(app.client_ini(0).unwrap().is_err());
    }

    #[test]
    fn an_ini_edit_on_a_hosts_screen_is_a_draft_that_counts_when_closing() {
        let (mut app, commands) = live_host(&with(&["iniRead", "iniEdit"]), json!({}));
        let base = "[ServerSettings]\nDifficultyOffset=0.5\n";
        answer(
            &app,
            "ini:one",
            json!({"files": {"GameUserSettings.ini": {"revision": "r1", "content": base}, "Game.ini": {"revision": "g1", "content": ""}}}),
        );
        let files = app.client_ini(0).expect("read").expect("served");
        let gus = files.iter().find(|f| f.name == "GameUserSettings.ini").unwrap();
        let mine = "[ServerSettings]\nDifficultyOffset=1\n";
        app.client_ini_edited("one", gus, mine);
        {
            let view = lock(&app.client.as_ref().unwrap().session.view);
            let draft = view.ini_draft("one", "GameUserSettings.ini").expect("drafted");
            assert_eq!(
                remote_host::ini_edit_body(draft),
                json!({"file": "GameUserSettings.ini", "baseRevision": "r1",
                    "edits": [{"section": "ServerSettings", "key": "DifficultyOffset", "value": "1", "base": "0.5"}]})
            );
            assert_eq!(view.close_blockers(), ["Unsaved edits to The Island: GameUserSettings.ini"]);
        }
        assert_eq!(app.client_ini_text("one", gus), mine, "the page shows the draft");
        assert!(calls(&commands).is_empty(), "nothing is saved by itself");
        app.client_ini_save("one", "GameUserSettings.ini");
        assert!(sent(&commands).iter().any(
            |c| matches!(c, Command::Save(drafts) if drafts.len() == 1 && drafts[0].profile_id == "one"
                && drafts[0].group == remote_host::INI_GROUP && drafts[0].field == "GameUserSettings.ini")
        ));
        // Typed back to the host's text, the draft goes.
        app.client_ini_edited("one", gus, base);
        assert!(lock(&app.client.as_ref().unwrap().session.view).drafts.is_empty());
    }

    #[test]
    fn remote_mods_copy_sends_revision_and_refuses_unsafe_legacy_replacement() {
        let opts = crate::mods::ModCopyOptions {
            replace: true,
            include_passive: false,
            include_disabled: true,
            include_dev: true,
        };
        let (mut app, commands) = live_host(&with(&["modCopy", "modCopyRevision"]), json!({}));
        assert!(app.client_mods_copy_refusal(opts).is_none());
        assert!(answers(&Dialog::CopyMods {
            index: 1,
            endpoint: "two".into(),
            from: Some("one".into()),
            options: opts,
            confirm_replace: None,
            worker: None,
            notice: None,
        }));
        let built = Built::mods_copy("one", "The Island", "two", "Dragontopia", opts, "reviewed");
        app.client_send(Some(0), built);
        assert_eq!(
            calls(&commands),
            [(
                "modCopy",
                "/api/host/1/profiles/one/mods/copy".to_owned(),
                json!({
                    "targetProfileId": "two",
                    "copyRevision": "reviewed",
                    "replace": true,
                    "includePassive": false,
                    "includeDisabled": true,
                    "includeDev": true
                })
            )]
        );

        for caps in [&["modUpdate"][..], &["modCopy", "modUpdate"][..]] {
            let (legacy, legacy_commands) = live_host(&with(caps), json!({}));
            assert!(legacy.client_mods_copy_refusal(opts).is_some());
            assert!(calls(&legacy_commands).is_empty());
        }
    }

    #[test]
    fn game_settings_go_to_each_chosen_server_of_the_host_in_a_request_of_its_own() {
        use crate::ui::tests::{click_named, draw_headless, TALL};
        let (mut app, commands) = live_host(&with(&["settingsCopy"]), json!({}));
        {
            let mut view = lock(&app.client.as_ref().unwrap().session.view);
            for (id, name, state) in [
                ("three", "Aberration", "stopped"),
                ("four", "Extinction", "running"),
                ("five", "Valguero", "working"),
            ] {
                view.servers.push(remote_host::RemoteServer {
                    id: id.into(),
                    name: name.into(),
                    map: "Aberration_WP".into(),
                    state: state.into(),
                    players: 0,
                });
            }
            view.generation += 1;
        }
        app.sync_mirror();
        for (n, folder) in [(1, "/srv/ark/two"), (3, "/srv/ark/two/")] {
            app.engine.config().servers[n].folder = folder.into();
        }
        let ctx = egui::Context::default();
        app.client_ask_open(Ask::CopySettings {
            id: "one".into(),
            to: Vec::new(),
        });
        let view = app.client.as_ref().unwrap().session.view.clone();
        let mut draw = |ui: &mut Ui| app.client_ask(ui.ctx());
        for _ in 0..2 {
            draw_headless(&ctx, TALL, Vec::new(), &mut draw);
        }
        let shown = draw_headless(&ctx, TALL, Vec::new(), &mut draw);
        assert!(shown.named("Replace settings on Box").unwrap().2, "nothing chosen yet");
        assert!(shown.named("Extinction").unwrap().2, "a running one can't be chosen");
        assert!(shown.text.contains("Stop it first"), "{}", shown.text);
        assert!(shown.text.contains("Busy, try again when it's done"), "{}", shown.text);
        let also = "Extinction runs from the same install as a chosen server";
        assert!(!shown.text.contains(also), "{}", shown.text);
        let unsent = "Your edits to The Island that aren't saved on Box yet aren't copied.";
        assert!(!shown.text.contains(unsent), "{}", shown.text);
        lock(&view).drafts.push(remote_host::Draft {
            host_id: "stub-host".into(),
            profile_id: "one".into(),
            group: remote_host::INI_GROUP.into(),
            field: "Game.ini".into(),
            base_revision: String::new(),
            base: Value::Null,
            value: json!("[S]\nA=1\n"),
            conflict: None,
        });
        click_named(&ctx, TALL, "All servers", &mut draw);
        let shown = draw_headless(&ctx, TALL, Vec::new(), &mut draw);
        assert!(shown.text.contains(also) && shown.text.contains(unsent), "{}", shown.text);
        click_named(&ctx, TALL, "Replace settings of 2 servers on Box", &mut draw);
        let copy = |to: &str| {
            let path = "/api/host/1/profiles/one/settings-copy".to_owned();
            ("settingsCopy", path, json!({"targetProfileId": to}))
        };
        assert_eq!(calls(&commands), [copy("two"), copy("three")]);
    }

    #[test]
    fn switching_servers_a_b_a_repopulates_remote_player_lists_from_cached_reads() {
        let (mut app, _commands) = live_host(&with(&["bans", "playerWhitelist", "playerHistory"]), json!({}));
        let at = Instant::now();
        {
            let mut view = lock(&app.client.as_ref().unwrap().session.view);
            view.reads.insert(
                "bans:one".into(),
                remote_host::Fetched {
                    at,
                    result: Ok(json!({"bans": ["ban-a"]})),
                },
            );
            view.reads.insert(
                "whitelist:one".into(),
                remote_host::Fetched {
                    at,
                    result: Ok(json!({"whitelist": ["wl-a"]})),
                },
            );
            view.reads.insert(
                "bans:two".into(),
                remote_host::Fetched {
                    at,
                    result: Ok(json!({"bans": ["ban-b"]})),
                },
            );
            view.reads.insert(
                "whitelist:two".into(),
                remote_host::Fetched {
                    at,
                    result: Ok(json!({"whitelist": ["wl-b"]})),
                },
            );
        }
        // Server A
        app.open_server(0);
        assert_eq!(app.client_player_lists(0), None);
        assert_eq!(app.players.listed(true), ["ban-a"]);
        assert_eq!(app.players.listed(false), ["wl-a"]);
        // Switch to Server B
        app.open_server(1);
        assert_eq!(app.client_player_lists(1), None);
        assert_eq!(app.players.listed(true), ["ban-b"]);
        assert_eq!(app.players.listed(false), ["wl-b"]);
        // Switch back to Server A while cached Fetched::at timestamps are unchanged
        app.open_server(0);
        assert_eq!(app.client_player_lists(0), None);
        assert_eq!(app.players.listed(true), ["ban-a"]);
        assert_eq!(app.players.listed(false), ["wl-a"]);
        assert!(!app.players.needs_host_lists("one"));
    }
}
