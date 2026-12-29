//! Connected-host support for O6 (global player search) and O10 (read-only lost character investigation).
//!
//! O6 reuses existing authorized host API reads (`playerHistory` and `players`) across all visible
//! profiles with bounded concurrency and host-scoped caching. O10 calls the dedicated read-only host
//! route (`POST /api/host/1/players/investigate`, operation `survivorInvestigate`) with logical IDs
//! only. Nothing here ever touches local game files, sends filesystem paths, or exposes secrets.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, NaiveDateTime, SecondsFormat, TimeZone, Utc};
use serde_json::{json, Value};

use super::{lock, segment, App, Command};
use crate::banlist::{valid_id, ID_HELP};
use crate::config::HistoryEntry;
use crate::engine::State;
use crate::logwatch::Player;
use crate::remote_host::Conn;
use crate::ui::players::investigate::{
    BackupCandidate, CandidateSource, IdentityLayer, InvestigationReport, InvestigationScope, LiveProfileFinding, LiveProfileKind,
    MapRelevance, RecoveryBlocker, RecoveryReadiness, SourceIssue, SourceIssueKind, TimelineEvent, TransferClue, UncertainLead,
};
use crate::ui::players::search::{ClusterMembership, OnlineReading, ProfileSnapshot};
use crate::ui::theme::{plural, when_text};

const HISTORY_TTL: Duration = Duration::from_secs(30);
const ROSTER_TTL: Duration = Duration::from_secs(10);
const READ_TIMEOUT: Duration = Duration::from_secs(15);
const INVESTIGATE_WAIT_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_IN_FLIGHT_READS: usize = 4;

struct RemoteHistory {
    entries: Arc<Vec<HistoryEntry>>,
    running_map: Option<String>,
    cluster: Option<ClusterMembership>,
}

struct CachedHistory {
    at: Instant,
    state: State,
    result: Result<RemoteHistory, String>,
}

struct RemoteRoster {
    players: Vec<Player>,
    partial: bool,
    running_map: Option<String>,
}

struct CachedRoster {
    at: Instant,
    result: Result<RemoteRoster, String>,
}

struct PendingRead {
    sent_at: Instant,
    sent_state: State,
    endpoint: String,
    kind: ReadKind,
}

struct ScheduleMembership {
    cluster: Option<ClusterMembership>,
    running_map: Option<String>,
}

fn is_active_state(state: State) -> bool {
    matches!(state, State::Starting | State::Running | State::Stopping)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadKind {
    History,
    Roster,
}

struct PendingInvestigation {
    key: String,
    host_id: String,
    eos_id: String,
    sent_at: Instant,
}

/// Per-connection in-memory cache for O6 global player search and O10 remote survivor investigation.
#[derive(Default)]
pub(in crate::ui) struct PlayerOpsState {
    host_id: String,
    histories: HashMap<String, CachedHistory>,
    // The search index checks Arc identity to decide whether to rebuild.
    empty_history: Arc<Vec<HistoryEntry>>,
    rosters: HashMap<String, CachedRoster>,
    read_seq: u64,
    pending_reads: HashMap<String, PendingRead>,
    investigation_seq: u64,
    pending_investigation: Option<PendingInvestigation>,
    pub(in crate::ui) investigation_error: Option<String>,
}

fn is_o6_history_key(key: &str) -> bool {
    key.starts_with("o6-history:")
}

fn is_o6_roster_key(key: &str) -> bool {
    key.starts_with("o6-players:")
}

fn is_o6_read_key(key: &str) -> bool {
    is_o6_history_key(key) || is_o6_roster_key(key)
}

fn is_o10_investigation_key(key: &str) -> bool {
    key.starts_with("o10-investigate:")
}

impl PlayerOpsState {
    fn reset_for_host(&mut self, host_id: &str, reads: &mut std::collections::BTreeMap<String, crate::remote_host::Fetched>) {
        if self.host_id == host_id {
            return;
        }
        reads.retain(|k, _| !is_o6_read_key(k) && !is_o10_investigation_key(k));
        self.pending_investigation = None;
        self.host_id = host_id.to_owned();
        self.histories.clear();
        self.rosters.clear();
        self.pending_reads.clear();
        self.investigation_error = None;
    }

    fn clear_all(&mut self, reads: &mut std::collections::BTreeMap<String, crate::remote_host::Fetched>) {
        reads.retain(|k, _| !is_o6_read_key(k) && !is_o10_investigation_key(k));
        self.pending_investigation = None;
        self.histories.clear();
        self.rosters.clear();
        self.pending_reads.clear();
        self.investigation_error = None;
    }

    fn clear_global(&mut self, reads: &mut std::collections::BTreeMap<String, crate::remote_host::Fetched>) {
        reads.retain(|k, _| !is_o6_read_key(k));
        self.histories.clear();
        self.rosters.clear();
        self.pending_reads.clear();
    }

    /// Forgets the reads under way, which a lost connection never answers, and keeps what was read before.
    fn drop_pending(&mut self, reads: &mut std::collections::BTreeMap<String, crate::remote_host::Fetched>) {
        reads.retain(|k, _| !is_o6_read_key(k));
        self.pending_reads.clear();
    }

    fn clear_kind(&mut self, kind: ReadKind, reads: &mut std::collections::BTreeMap<String, crate::remote_host::Fetched>) {
        self.pending_reads.retain(|_, meta| meta.kind != kind);
        reads.retain(|k, _| match kind {
            ReadKind::History => !is_o6_history_key(k),
            ReadKind::Roster => !is_o6_roster_key(k),
        });
        match kind {
            ReadKind::History => self.histories.clear(),
            ReadKind::Roster => self.rosters.clear(),
        }
    }

    fn prune_inactive(
        &mut self,
        active_endpoints: &HashSet<&str>,
        running_endpoints: &HashSet<&str>,
        reads: &mut std::collections::BTreeMap<String, crate::remote_host::Fetched>,
    ) {
        let stale_keys: Vec<String> = self
            .pending_reads
            .iter()
            .filter(|(_, meta)| {
                !active_endpoints.contains(meta.endpoint.as_str())
                    || (meta.kind == ReadKind::Roster && !running_endpoints.contains(meta.endpoint.as_str()))
            })
            .map(|(k, _)| k.clone())
            .collect();
        for key in stale_keys {
            self.pending_reads.remove(&key);
            reads.remove(&key);
        }
        self.histories.retain(|ep, _| active_endpoints.contains(ep.as_str()));
        self.rosters.retain(|ep, _| running_endpoints.contains(ep.as_str()));
    }

    fn sweep_orphan_o6_reads(&self, reads: &mut std::collections::BTreeMap<String, crate::remote_host::Fetched>) {
        reads.retain(|k, _| !is_o6_read_key(k) || self.pending_reads.contains_key(k));
    }

    fn sweep_orphan_o10_reads(&self, reads: &mut std::collections::BTreeMap<String, crate::remote_host::Fetched>) {
        let active_key = self.pending_investigation.as_ref().map(|p| p.key.as_str());
        reads.retain(|k, _| !is_o10_investigation_key(k) || active_key == Some(k.as_str()));
    }

    fn has_pending(&self, endpoint: &str, kind: ReadKind) -> bool {
        self.pending_reads
            .values()
            .any(|meta| meta.endpoint == endpoint && meta.kind == kind)
    }

    fn next_read_key(&mut self, host_id: &str, endpoint: &str, kind: ReadKind) -> String {
        self.read_seq = self.read_seq.wrapping_add(1);
        let prefix = match kind {
            ReadKind::History => "o6-history",
            ReadKind::Roster => "o6-players",
        };
        format!("{prefix}:{host_id}:{endpoint}:{}", self.read_seq)
    }
}

/// Result of preparing connected-host snapshots for O6 global player search.
pub(in crate::ui) enum RemoteGlobalPlayers {
    /// The connection is coming back. What was read before still stands.
    Waiting(String),
    Unavailable(String),
    Ready {
        host_name: String,
        snapshots: Vec<ProfileSnapshot>,
        history_incomplete: Vec<(String, String)>,
        loading_count: usize,
    },
}

/// Result of polling an in-flight O10 remote survivor investigation.
pub(in crate::ui) enum RemoteInvestigationPoll {
    Idle,
    Pending(String),
    Done(Box<InvestigationReport>),
    Failed,
}

fn parse_history_response(body: &Value, endpoint: &str, host: &str) -> Result<RemoteHistory, String> {
    if body["profileId"].as_str() != Some(endpoint) {
        return Err(format!("{host} returned player history for a different server."));
    }
    let invalid = || format!("{host} returned incomplete player history.");
    let items = body["players"].as_array().ok_or_else(invalid)?;
    let mut entries = Vec::with_capacity(items.len());
    for p in items {
        let time = |field: &str| match p.get(field) {
            Some(Value::Null) | None => Ok(String::new()),
            Some(Value::String(s)) => Ok(s.clone()),
            _ => Err(invalid()),
        };
        let id = p["id"].as_str().filter(|s| !s.trim().is_empty()).ok_or_else(invalid)?.to_owned();
        entries.push(HistoryEntry {
            name: p["name"].as_str().ok_or_else(invalid)?.to_owned(),
            profile: p["profile"].as_str().unwrap_or_default().to_owned(),
            id,
            first_seen: time("firstSeen")?,
            last_seen: time("lastSeen")?,
            sessions: u32::try_from(p["sessions"].as_u64().ok_or_else(invalid)?).map_err(|_| invalid())?,
        });
    }
    let running_map = match body.get("runningMap") {
        None | Some(Value::Null) => None,
        Some(Value::String(map)) => {
            let trimmed = map.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Some(_) => return Err(invalid()),
    };
    let cluster = match body.get("clusterId") {
        None => None,
        Some(Value::Null) => Some(ClusterMembership::Unknown),
        Some(Value::String(id)) => Some(ClusterMembership::from_id(id)),
        Some(_) => return Err(invalid()),
    };
    Ok(RemoteHistory {
        entries: Arc::new(entries),
        running_map,
        cluster,
    })
}

fn parse_roster_response(body: &Value, endpoint: &str, host: &str) -> Result<RemoteRoster, String> {
    if body["profileId"].as_str() != Some(endpoint) {
        return Err(format!("{host} returned an online roster for a different server."));
    }
    let invalid = || format!("{host} returned an incomplete online roster.");
    let items = body["players"].as_array().ok_or_else(invalid)?;
    let mut players = Vec::with_capacity(items.len());
    for p in items {
        let name = p["name"].as_str().ok_or_else(invalid)?.to_owned();
        let id = p["id"].as_str().ok_or_else(invalid)?.to_owned();
        let profile = p["profile"].as_str().unwrap_or_default().to_owned();
        players.push(Player { name, id, profile });
    }
    // The profile list and this roster can describe different moments in a restart.
    let partial = body["partial"] != false || body["state"] != "running";
    let not_running = body.get("state").and_then(Value::as_str).is_some_and(|s| s != "running");
    let running_map = if not_running {
        None
    } else {
        body["runningMap"]
            .as_str()
            .map(str::trim)
            .filter(|map| !map.is_empty())
            .map(str::to_owned)
    };
    Ok(RemoteRoster {
        players,
        partial,
        running_map,
    })
}

pub(super) fn parse_utc_to_local(val: &Value) -> Option<DateTime<Local>> {
    val.as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Local))
}

/// Strips any unexpected path separators from host-returned filenames as defense in depth.
fn safe_basename(raw: &str) -> String {
    let trimmed = raw.trim();
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    if base.is_empty() || base == "." || base == ".." {
        "unknown".into()
    } else {
        base.to_owned()
    }
}

fn parse_investigation_report(body: &Value, expected_eos: &str, host_name: &str) -> Result<InvestigationReport, String> {
    let invalid = || format!("{host_name} returned an invalid survivor investigation report.");
    let eos_id = body["eosId"]
        .as_str()
        .map(str::trim)
        .filter(|s| valid_id(s))
        .ok_or_else(invalid)?
        .to_ascii_lowercase();
    if !eos_id.eq_ignore_ascii_case(expected_eos) {
        return Err(format!("{host_name} returned an investigation report for a different player."));
    }

    let str_vec = |field: &str| -> Vec<String> {
        body[field]
            .as_array()
            .map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default()
    };

    let usize_of = |field: &str| -> usize { body[field].as_u64().map(|v| usize::try_from(v).unwrap_or(usize::MAX)).unwrap_or(0) };

    let live_profiles = body["liveProfiles"]
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .map(|item| {
            let kind = match item["kind"].as_str() {
                Some("active_arkprofile") => LiveProfileKind::ActiveArkProfile,
                Some("profilebak") => LiveProfileKind::GameBackupProfileBak,
                _ => return Err(invalid()),
            };
            let file_name = safe_basename(item["fileName"].as_str().ok_or_else(invalid)?);
            let path_differs = item["pathDiffers"].as_bool().unwrap_or(false);
            Ok(LiveProfileFinding {
                local_revision: None,
                endpoints: item["profileIds"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                    .unwrap_or_default(),
                server_names: item["serverNames"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                    .unwrap_or_default(),
                map: item["map"].as_str().unwrap_or_default().to_owned(),
                path: PathBuf::from(file_name),
                configured_differs: None,
                path_differs_note: path_differs.then(|| format!("Active save folder on {host_name} differs from the configured folder")),
                kind,
                size: item["sizeBytes"].as_u64().unwrap_or(0),
                modified: parse_utc_to_local(&item["modifiedUtc"]),
                server_running: item["serverRunning"].as_bool().unwrap_or(false),
                save_in_progress: item["saveInProgress"].as_bool().unwrap_or(false),
            })
        })
        .collect::<Result<Vec<_>, String>>()?;

    let transfer_clues = body["transferClues"]
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .map(|item| {
            let file_name = safe_basename(item["fileName"].as_str().ok_or_else(invalid)?);
            let path_differs = item["pathDiffers"].as_bool().unwrap_or(false);
            Ok(TransferClue {
                cluster_id: item["clusterId"].as_str().unwrap_or_default().to_owned(),
                server_names: item["serverNames"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                    .unwrap_or_default(),
                folder: PathBuf::new(),
                configured_differs: None,
                path_differs_note: path_differs.then(|| format!("Active cluster folder on {host_name} differs from the configured folder")),
                file_name,
                size: item["sizeBytes"].as_u64().unwrap_or(0),
                modified: parse_utc_to_local(&item["modifiedUtc"]),
                any_server_running: item["anyServerRunning"].as_bool().unwrap_or(false),
            })
        })
        .collect::<Result<Vec<_>, String>>()?;

    let candidates = body["candidates"]
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .map(|item| {
            let source = match item["source"].as_str() {
                Some("player_backup") => CandidateSource::PlayerBackup,
                Some("world_backup") => CandidateSource::WorldBackup,
                _ => return Err(invalid()),
            };
            let relevance = match item["relevance"].as_str() {
                Some("expected_source") => MapRelevance::ExpectedSource,
                Some("expected_destination") => MapRelevance::ExpectedDestination,
                Some("same_cluster") => MapRelevance::SameCluster,
                _ => MapRelevance::OtherMap,
            };
            let archive_name = safe_basename(item["archiveName"].as_str().ok_or_else(invalid)?);
            Ok(BackupCandidate {
                endpoint: item["profileId"].as_str().ok_or_else(invalid)?.to_owned(),
                server_name: item["serverName"].as_str().unwrap_or_default().to_owned(),
                map: item["map"].as_str().unwrap_or_default().to_owned(),
                cluster_id: item["clusterId"].as_str().unwrap_or_default().to_owned(),
                source,
                archive_path: PathBuf::from(archive_name),
                entry_name: safe_basename(item["entryName"].as_str().unwrap_or_default()),
                entry_size: item["entrySizeBytes"].as_u64().unwrap_or(0),
                archive_size: item["archiveSizeBytes"].as_u64().unwrap_or(0),
                archive_stamp: None,
                recovery_revision: item["recoveryRevision"]
                    .as_str()
                    .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                    .map(str::to_owned),
                profile_crc32: item["profileCrc32"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| s.len() == 8 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                    .map(str::to_ascii_lowercase),
                timestamp: parse_utc_to_local(&item["timestampUtc"]),
                manual: item["manual"].as_bool().unwrap_or(false),
                relevance,
                selection_reason: item["selectionReason"].as_str().unwrap_or_default().to_owned(),
                elapsed_text: item["elapsedText"].as_str().unwrap_or_default().to_owned(),
                progress_note: item["progressNote"].as_str().unwrap_or_default().to_owned(),
            })
        })
        .collect::<Result<Vec<_>, String>>()?;

    let uncertain_leads = body["uncertainLeads"]
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .map(|item| {
            let archive_name = safe_basename(item["archiveName"].as_str().unwrap_or_default());
            UncertainLead {
                server_name: item["serverName"].as_str().unwrap_or_default().to_owned(),
                map: item["map"].as_str().unwrap_or_default().to_owned(),
                archive_path: PathBuf::from(archive_name),
                entry_name: item["entryName"].as_str().unwrap_or_default().to_owned(),
                timestamp: parse_utc_to_local(&item["timestampUtc"]),
                reason: item["reason"].as_str().unwrap_or_default().to_owned(),
            }
        })
        .collect();

    let timeline = body["timeline"]
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .map(|item| {
            let timestamp = parse_utc_to_local(&item["timestampUtc"]);
            let layer = match item["layer"].as_str() {
                Some("survivor") => IdentityLayer::Survivor,
                Some("transfer_clue") => IdentityLayer::TransferClue,
                _ => IdentityLayer::Account,
            };
            TimelineEvent {
                timestamp,
                time_text: when_text(timestamp),
                layer,
                server_name: item["serverName"].as_str().unwrap_or_default().to_owned(),
                summary: item["summary"].as_str().unwrap_or_default().to_owned(),
                detail: item["detail"].as_str().unwrap_or_default().to_owned(),
            }
        })
        .collect();

    let issues: Vec<SourceIssue> = body["issues"]
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .map(|item| {
            let kind = match item["kind"].as_str() {
                Some("unverified_run") => SourceIssueKind::UnverifiedRun,
                Some("unreachable") => SourceIssueKind::Unreachable,
                Some("symlink_skipped") => SourceIssueKind::SymlinkSkipped,
                Some("unreadable") => SourceIssueKind::Unreadable,
                Some("running_or_locked") => SourceIssueKind::RunningOrLocked,
                _ => SourceIssueKind::Truncated,
            };
            SourceIssue {
                scope: item["scope"].as_str().unwrap_or_default().to_owned(),
                path: None,
                kind,
                detail: item["detail"].as_str().unwrap_or_default().to_owned(),
            }
        })
        .collect();

    let timed_out = body["timedOut"].as_bool().unwrap_or(false);
    let unreadable_archives = usize_of("unreadableArchives");
    let truncated = body["truncated"].as_bool().unwrap_or(false);
    let host_blocked = body["readiness"]["blocked"].as_bool().unwrap_or(false);

    let mut blockers: Vec<RecoveryBlocker> = body["readiness"]["blockers"]
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .map(|b| RecoveryBlocker {
            title: b["title"].as_str().unwrap_or_default().to_owned(),
            detail: b["detail"].as_str().unwrap_or_default().to_owned(),
        })
        .collect();

    let has_truncated_issue = issues.iter().any(|issue| issue.kind == SourceIssueKind::Truncated);
    let has_unreadable_issue = issues.iter().any(|issue| {
        matches!(
            issue.kind,
            SourceIssueKind::UnverifiedRun | SourceIssueKind::Unreachable | SourceIssueKind::SymlinkSkipped | SourceIssueKind::Unreadable
        )
    });
    if blockers.is_empty() {
        if truncated || has_truncated_issue {
            blockers.push(RecoveryBlocker {
                title: "Incomplete check".into(),
                detail: format!("{host_name} didn't look at every file. See what is listed below before you restore anything."),
            });
        }
        if timed_out || unreadable_archives > 0 || has_unreadable_issue {
            let detail = if timed_out {
                format!(
                    "{host_name} ran out of time before it had looked everywhere ({} couldn't be read). Stop the cluster or search less, then check again.",
                    plural(unreadable_archives, "backup file")
                )
            } else {
                format!(
                    "{host_name} couldn't read everything ({} missing). Make sure its drives are connected and check again.",
                    plural(unreadable_archives, "backup file")
                )
            };
            blockers.push(RecoveryBlocker {
                title: "Some places couldn't be read".into(),
                detail,
            });
        }
        if host_blocked && blockers.is_empty() {
            blockers.push(RecoveryBlocker {
                title: "Not ready to restore".into(),
                detail: format!("{host_name} says this player can't be restored yet."),
            });
        }
    }

    Ok(InvestigationReport {
        remote_host: Some(host_name.to_owned()),
        eos_id,
        account_names: str_vec("accountNames"),
        survivor_names: str_vec("survivorNames"),
        scanned_at: parse_utc_to_local(&body["scannedAtUtc"]).unwrap_or_else(Local::now),
        cancelled: false,
        timed_out,
        profiles_checked: usize_of("profilesChecked"),
        save_roots_checked: usize_of("saveRootsChecked"),
        cluster_roots_checked: usize_of("clusterRootsChecked"),
        backup_roots_checked: usize_of("backupRootsChecked"),
        archives_inspected: usize_of("archivesInspected"),
        unreadable_archives,
        truncated,
        tribe_files_seen: usize_of("tribeFilesSeen"),
        live_profiles,
        transfer_clues,
        candidates,
        uncertain_leads,
        timeline,
        issues,
        readiness: RecoveryReadiness { blockers },
    })
}

/// The host is away for now and is being tried again. Any other refusal can mean this account lost its access.
fn waiting(conn: &Conn) -> bool {
    matches!(
        conn,
        Conn::Connecting | Conn::Stale { .. } | Conn::Reconnecting { .. } | Conn::NotRunning { .. } | Conn::LockedOut { .. }
    )
}

impl App {
    pub(in crate::ui) fn host_coming_back(&self) -> bool {
        self.client
            .as_ref()
            .is_some_and(|link| waiting(&lock(&link.session.view).machine.conn))
    }

    /// Stable scope token identifying either local desktop or the currently connected host,
    /// used to clear in-memory O6/O10 caches whenever the active host or mode changes.
    pub(in crate::ui) fn player_ops_scope_key(&self) -> String {
        let Some(link) = self.client.as_ref() else {
            return "local".into();
        };
        let host_id = lock(&link.session.view).host_id.clone().unwrap_or_else(|| link.host_name());
        format!("host:{host_id}")
    }

    /// True when connected to a host that supports at least one O6 data source (`playerHistory` or `players`).
    pub(in crate::ui) fn client_can_global_search(&self) -> bool {
        let Some(link) = self.client.as_ref() else { return false };
        let view = lock(&link.session.view);
        view.has_operation("playerHistory") || view.has_operation("players")
    }

    /// Clears cached O6/O10 state for the active host connection.
    pub(in crate::ui) fn client_clear_player_ops(&mut self) {
        let Some(link) = self.client.as_mut() else { return };
        let mut view = lock(&link.session.view);
        link.player_ops.clear_all(&mut view.reads);
    }

    /// Drives bounded, authorized host reads for O6 global player search and returns the current
    /// per-profile snapshots and partial-coverage metadata.
    pub(in crate::ui) fn client_global_player_snapshots(&mut self, now: DateTime<Local>, force_refresh: bool) -> RemoteGlobalPlayers {
        let Some(link) = self.client.as_mut() else {
            return RemoteGlobalPlayers::Unavailable("Not connected to a host.".into());
        };
        let host_name = link.host_name();
        let (host_id, conn_reason, has_history, no_players, schedule_meta, loaded_cluster_ids) = {
            let view = lock(&link.session.view);
            let conn_reason = view.machine.conn.reason(Instant::now(), view.machine.last_ok);
            let host_id = view.host_id.clone().unwrap_or_else(|| host_name.clone());
            let schedule_meta: HashMap<String, ScheduleMembership> = view
                .schedule
                .profiles
                .iter()
                .map(|(id, (_, grant))| {
                    // Beta 3 sent the configured cluster alone, even for a running map.
                    let cluster = match grant.get("clusterId").filter(|_| grant.get("runningMap").is_some()) {
                        Some(Value::String(raw)) => Some(ClusterMembership::from_id(raw)),
                        Some(Value::Null) => Some(ClusterMembership::Unknown),
                        _ => None,
                    };
                    let running_map = grant
                        .get("runningMap")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|map| !map.is_empty())
                        .map(str::to_owned);
                    (id.clone(), ScheduleMembership { cluster, running_map })
                })
                .collect();
            let loaded_cluster_ids: HashSet<String> = view
                .settings
                .iter()
                .filter(|(_, doc)| doc.pointer("/settings/launch_and_map/cluster_id").is_some())
                .map(|(id, _)| id.clone())
                .collect();
            (
                host_id,
                conn_reason,
                view.has_operation("playerHistory"),
                view.operation_refusal("players", &host_name),
                schedule_meta,
                loaded_cluster_ids,
            )
        };
        if let Some(reason) = conn_reason {
            let mut view = lock(&link.session.view);
            if waiting(&view.machine.conn) {
                link.player_ops.drop_pending(&mut view.reads);
                return RemoteGlobalPlayers::Waiting(reason);
            }
            link.player_ops.clear_global(&mut view.reads);
            return RemoteGlobalPlayers::Unavailable(reason);
        }
        if !has_history && no_players.is_some() {
            let mut view = lock(&link.session.view);
            link.player_ops.clear_global(&mut view.reads);
            return RemoteGlobalPlayers::Unavailable(no_players.unwrap_or_default());
        }
        let has_players = no_players.is_none();

        // Capture visible mirrored profiles from the client mirror engine (never local files or unsaved drafts).
        let mirrored: Vec<(String, String, String, Option<ClusterMembership>, State)> = {
            let config = self.engine.config();
            let live = self.engine.live();
            let host_copy = &self.client.as_ref().expect("client still connected").host_copy;
            config
                .servers
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    let state = live.get(i).map_or(State::Stopped, |l| l.state);
                    let host_server = host_copy.get(&s.endpoint);
                    let map = host_server.map_or_else(|| s.map.clone(), |h| h.map.clone());
                    // Opening a legacy profile proves only its next-start settings.
                    let opened_cluster = host_server
                        .filter(|_| !is_active_state(state) && loaded_cluster_ids.contains(&s.endpoint))
                        .map(|source| ClusterMembership::from_id(&crate::launch::cluster_place(source).0));
                    (s.endpoint.clone(), s.name.clone(), map, opened_cluster, state)
                })
                .collect()
        };

        let link = self.client.as_mut().expect("client still connected");
        let active_endpoints: HashSet<&str> = mirrored.iter().map(|(ep, _, _, _, _)| ep.as_str()).collect();
        let running_endpoints: HashSet<&str> = mirrored
            .iter()
            .filter(|(_, _, _, _, state)| *state == State::Running)
            .map(|(ep, _, _, _, _)| ep.as_str())
            .collect();

        // Sync host switch, revoke dropped capabilities/profiles, and collect completed reads from `view.reads`.
        let (completed, timed_out): (Vec<(String, PendingRead, crate::remote_host::Fetched)>, Vec<PendingRead>) = {
            let mut view = lock(&link.session.view);
            link.player_ops.reset_for_host(&host_id, &mut view.reads);
            if !has_history {
                link.player_ops.clear_kind(ReadKind::History, &mut view.reads);
            }
            if !has_players {
                link.player_ops.clear_kind(ReadKind::Roster, &mut view.reads);
            }
            link.player_ops
                .prune_inactive(&active_endpoints, &running_endpoints, &mut view.reads);
            if force_refresh {
                link.player_ops.clear_global(&mut view.reads);
            }
            link.player_ops.sweep_orphan_o6_reads(&mut view.reads);

            let mut stale_keys = Vec::new();
            let mut finished_keys = Vec::new();
            for (key, meta) in &link.player_ops.pending_reads {
                if let Some(fetched) = view.reads.get(key) {
                    if fetched.at < meta.sent_at {
                        stale_keys.push(key.clone());
                    } else {
                        finished_keys.push(key.clone());
                    }
                }
            }
            for key in stale_keys {
                view.reads.remove(&key);
            }
            let mut out = Vec::with_capacity(finished_keys.len());
            for key in finished_keys {
                if let (Some(meta), Some(fetched)) = (link.player_ops.pending_reads.remove(&key), view.reads.remove(&key)) {
                    out.push((key, meta, fetched));
                }
            }

            // Expire any stuck in-flight reads and drop their keys from `view.reads`.
            let timed_out_keys: Vec<String> = link
                .player_ops
                .pending_reads
                .iter()
                .filter(|(_, meta)| meta.sent_at.elapsed() >= READ_TIMEOUT)
                .map(|(k, _)| k.clone())
                .collect();
            let mut expired = Vec::with_capacity(timed_out_keys.len());
            for key in timed_out_keys {
                view.reads.remove(&key);
                if let Some(meta) = link.player_ops.pending_reads.remove(&key) {
                    expired.push(meta);
                }
            }
            (out, expired)
        };

        for (_, meta, fetched) in completed {
            if !active_endpoints.contains(meta.endpoint.as_str()) {
                continue;
            }
            match meta.kind {
                ReadKind::History if has_history => {
                    let parsed = fetched
                        .result
                        .and_then(|body| parse_history_response(&body, &meta.endpoint, &host_name));
                    link.player_ops.histories.insert(
                        meta.endpoint,
                        CachedHistory {
                            at: fetched.at,
                            state: meta.sent_state,
                            result: parsed,
                        },
                    );
                }
                ReadKind::Roster if has_players && running_endpoints.contains(meta.endpoint.as_str()) => {
                    let parsed = fetched
                        .result
                        .and_then(|body| parse_roster_response(&body, &meta.endpoint, &host_name));
                    link.player_ops.rosters.insert(
                        meta.endpoint,
                        CachedRoster {
                            at: fetched.at,
                            result: parsed,
                        },
                    );
                }
                _ => {}
            }
        }

        for meta in timed_out {
            match meta.kind {
                ReadKind::History if has_history && active_endpoints.contains(meta.endpoint.as_str()) => {
                    link.player_ops.histories.insert(
                        meta.endpoint,
                        CachedHistory {
                            at: Instant::now(),
                            state: meta.sent_state,
                            result: Err("Timed out waiting for player history from host".into()),
                        },
                    );
                }
                ReadKind::Roster if has_players && running_endpoints.contains(meta.endpoint.as_str()) => {
                    link.player_ops.rosters.insert(
                        meta.endpoint,
                        CachedRoster {
                            at: Instant::now(),
                            result: Err("Timed out waiting for online roster from host".into()),
                        },
                    );
                }
                _ => {}
            }
        }
        drop(active_endpoints);
        drop(running_endpoints);

        // Serve missing data first, then the oldest response. On slow links the
        // first few profiles can already be stale before the last is ever read.
        let mut due = Vec::new();
        for (endpoint, _, _, _, state) in &mirrored {
            if has_history && !link.player_ops.has_pending(endpoint, ReadKind::History) {
                let at = link.player_ops.histories.get(endpoint).map(|c| c.at);
                if at.is_none_or(|last| last.elapsed() >= HISTORY_TTL) {
                    due.push((at, endpoint, *state, ReadKind::History));
                }
            }
            if has_players && *state == State::Running && !link.player_ops.has_pending(endpoint, ReadKind::Roster) {
                let at = link.player_ops.rosters.get(endpoint).map(|c| c.at);
                if at.is_none_or(|last| last.elapsed() >= ROSTER_TTL) {
                    due.push((at, endpoint, *state, ReadKind::Roster));
                }
            }
        }
        due.sort_by_key(|(at, ..)| *at);
        let available = MAX_IN_FLIGHT_READS.saturating_sub(link.player_ops.pending_reads.len());
        for (_, endpoint, sent_state, kind) in due.into_iter().take(available) {
            let (operation, resource) = match kind {
                ReadKind::History => ("playerHistory", "players/history"),
                ReadKind::Roster => ("players", "players"),
            };
            let path = format!("/api/host/1/profiles/{}/{resource}", segment(endpoint));
            let key = link.player_ops.next_read_key(&host_id, endpoint, kind);
            let meta = PendingRead {
                sent_at: Instant::now(),
                sent_state,
                endpoint: endpoint.clone(),
                kind,
            };
            link.player_ops.pending_reads.insert(key.clone(), meta);
            link.session.send(Command::Read { key, operation, path });
        }

        // Build per-profile snapshots and explicit coverage notices.
        let mut snapshots = Vec::with_capacity(mirrored.len());
        let mut history_incomplete = Vec::new();
        if !has_history {
            history_incomplete.push((host_name.clone(), "Host does not support player history".into()));
        }

        let empty_history = Arc::clone(&link.player_ops.empty_history);
        for (endpoint, server_name, mut map, opened_cluster, state) in mirrored {
            let mut history_running_map = None;
            let mut history_cluster = None;
            let history = if has_history {
                match link.player_ops.histories.get(&endpoint) {
                    Some(CachedHistory {
                        at,
                        state: cached_state,
                        result: Ok(remote),
                    }) => {
                        if at.elapsed() < HISTORY_TTL && is_active_state(*cached_state) == is_active_state(state) {
                            history_running_map.clone_from(&remote.running_map);
                            history_cluster.clone_from(&remote.cluster);
                        }
                        Arc::clone(&remote.entries)
                    }
                    Some(CachedHistory { result: Err(why), .. }) => {
                        history_incomplete.push((server_name.clone(), why.clone()));
                        Arc::clone(&empty_history)
                    }
                    None => {
                        history_incomplete.push((server_name.clone(), "Waiting for history from host".into()));
                        Arc::clone(&empty_history)
                    }
                }
            } else {
                Arc::clone(&empty_history)
            };

            let mut roster_running_map = None;
            let mut observed_at = now;
            let (online_players, reading) = match state {
                State::Stopped | State::Updating | State::Installing | State::Busy => (Vec::new(), OnlineReading::Stopped),
                State::Starting => (Vec::new(), OnlineReading::Incomplete("Server is still starting".into())),
                State::Stopping => (Vec::new(), OnlineReading::Incomplete("Server is stopping".into())),
                State::Running => {
                    if !has_players {
                        (Vec::new(), OnlineReading::Incomplete("Host does not expose online rosters".into()))
                    } else {
                        match link.player_ops.rosters.get(&endpoint) {
                            Some(CachedRoster { result: Ok(roster), at }) => {
                                let age = at.elapsed();
                                if age < ROSTER_TTL {
                                    roster_running_map.clone_from(&roster.running_map);
                                }
                                if let Ok(delay) = chrono::TimeDelta::from_std(age) {
                                    observed_at = now - delay;
                                }
                                let reading = if age >= ROSTER_TTL {
                                    OnlineReading::Incomplete("Waiting for a fresh player roster".into())
                                } else if roster.partial {
                                    OnlineReading::Incomplete("Host reported a partial player roster".into())
                                } else {
                                    OnlineReading::Live
                                };
                                (roster.players.clone(), reading)
                            }
                            Some(CachedRoster { result: Err(why), .. }) => (Vec::new(), OnlineReading::Incomplete(why.clone())),
                            None => (Vec::new(), OnlineReading::Incomplete("Waiting for online roster from host".into())),
                        }
                    }
                }
            };

            let sched = schedule_meta.get(&endpoint);
            if let Some(active) = is_active_state(state)
                .then(|| {
                    roster_running_map
                        .or_else(|| sched.and_then(|s| s.running_map.clone()))
                        .or(history_running_map)
                })
                .flatten()
            {
                map = active;
            }
            let cluster = sched
                .and_then(|s| s.cluster.clone())
                .or(history_cluster)
                .or(opened_cluster)
                .unwrap_or(ClusterMembership::Unknown);

            snapshots.push(ProfileSnapshot {
                endpoint,
                server_name,
                map,
                cluster,
                history,
                online_players,
                reading,
                observed_at,
            });
        }

        let loading_count = link.player_ops.pending_reads.len();
        RemoteGlobalPlayers::Ready {
            host_name,
            snapshots,
            history_incomplete,
            loading_count,
        }
    }

    /// Starts a read-only O10 survivor investigation on the connected host using logical IDs only.
    pub(in crate::ui) fn client_start_survivor_investigation(
        &mut self,
        eos_id: &str,
        source_endpoint: Option<&str>,
        destination_endpoint: Option<&str>,
        incident_time: Option<NaiveDateTime>,
        scope: InvestigationScope,
        anchor_endpoint: Option<&str>,
    ) -> Result<(), String> {
        let trimmed_eos = eos_id.trim().to_ascii_lowercase();
        if !valid_id(&trimmed_eos) {
            return Err(ID_HELP.into());
        }
        let Some(link) = self.client.as_mut() else {
            return Err("Not connected to a host.".into());
        };
        if let Some(why) = link.refusal("survivorInvestigate") {
            return Err(why);
        }

        let host_id = {
            let mut view = lock(&link.session.view);
            let host_id = view.host_id.clone().unwrap_or_else(|| link.host_name());
            link.player_ops.reset_for_host(&host_id, &mut view.reads);
            link.player_ops.pending_investigation = None;
            link.player_ops.sweep_orphan_o10_reads(&mut view.reads);
            host_id
        };

        let incident_utc = incident_time.and_then(|dt| {
            Local
                .from_local_datetime(&dt)
                .earliest()
                .map(|local| local.with_timezone(&Utc).to_rfc3339_opts(SecondsFormat::Secs, true))
        });
        let scope_str = match scope {
            InvestigationScope::ClusterOrAll => "cluster",
            InvestigationScope::AllLocalServers => "all",
        };
        let mut body = json!({
            "eosId": trimmed_eos,
            "scope": scope_str,
        });
        if let Some(ep) = source_endpoint {
            body["sourceProfileId"] = json!(ep);
        }
        if let Some(ep) = destination_endpoint {
            body["destinationProfileId"] = json!(ep);
        }
        if let Some(ep) = anchor_endpoint {
            body["anchorProfileId"] = json!(ep);
        }
        if let Some(utc) = incident_utc {
            body["incidentTimeUtc"] = json!(utc);
        }

        link.player_ops.investigation_seq = link.player_ops.investigation_seq.wrapping_add(1);
        let key = format!("o10-investigate:{host_id}:{}", link.player_ops.investigation_seq);
        link.player_ops.investigation_error = None;
        link.player_ops.pending_investigation = Some(PendingInvestigation {
            key: key.clone(),
            host_id,
            eos_id: trimmed_eos,
            sent_at: Instant::now(),
        });
        link.session.send(Command::Preview {
            key,
            operation: "survivorInvestigate",
            path: "/api/host/1/players/investigate".into(),
            body,
        });
        Ok(())
    }

    /// Cancels any in-flight O10 remote survivor investigation and drops its pending result key.
    pub(in crate::ui) fn client_cancel_survivor_investigation(&mut self) {
        let Some(link) = self.client.as_mut() else { return };
        link.player_ops.pending_investigation = None;
        let mut view = lock(&link.session.view);
        link.player_ops.sweep_orphan_o10_reads(&mut view.reads);
        link.player_ops.investigation_error = None;
    }

    /// Polls any in-flight O10 remote survivor investigation.
    pub(in crate::ui) fn client_poll_survivor_investigation(&mut self) -> RemoteInvestigationPoll {
        let Some(link) = self.client.as_mut() else {
            return RemoteInvestigationPoll::Idle;
        };
        let host_name = link.host_name();
        let Some(pending) = link.player_ops.pending_investigation.as_ref() else {
            let mut view = lock(&link.session.view);
            link.player_ops.sweep_orphan_o10_reads(&mut view.reads);
            return RemoteInvestigationPoll::Idle;
        };
        let key = pending.key.clone();
        let expected_host = pending.host_id.clone();
        let expected_eos = pending.eos_id.clone();
        let sent_at = pending.sent_at;
        let elapsed = sent_at.elapsed();

        let (current_host, conn_blocked, has_op, fetched) = {
            let mut view = lock(&link.session.view);
            link.player_ops.sweep_orphan_o10_reads(&mut view.reads);
            let current_host = view.host_id.clone().unwrap_or_else(|| host_name.clone());
            let conn_blocked = view.machine.conn.reason(Instant::now(), view.machine.last_ok).is_some();
            let has_op = view.has_operation("survivorInvestigate");
            let fetched = match view.reads.get(&key) {
                Some(f) if f.at < sent_at => {
                    view.reads.remove(&key);
                    None
                }
                Some(_) => view.reads.remove(&key),
                None => None,
            };
            (current_host, conn_blocked, has_op, fetched)
        };

        if current_host != expected_host || conn_blocked || !has_op {
            link.player_ops.pending_investigation = None;
            link.player_ops.investigation_error = None;
            return RemoteInvestigationPoll::Idle;
        }

        if let Some(fetched) = fetched {
            link.player_ops.pending_investigation = None;
            return match fetched
                .result
                .and_then(|body| parse_investigation_report(&body, &expected_eos, &host_name))
            {
                Ok(report) => {
                    link.player_ops.investigation_error = None;
                    RemoteInvestigationPoll::Done(Box::new(report))
                }
                Err(why) => {
                    link.player_ops.investigation_error = Some(why);
                    RemoteInvestigationPoll::Failed
                }
            };
        }

        if elapsed >= INVESTIGATE_WAIT_TIMEOUT {
            link.player_ops.pending_investigation = None;
            let mut view = lock(&link.session.view);
            link.player_ops.sweep_orphan_o10_reads(&mut view.reads);
            let why = format!("{host_name} didn't answer the check in time. Check again.");
            link.player_ops.investigation_error = Some(why);
            return RemoteInvestigationPoll::Failed;
        }

        RemoteInvestigationPoll::Pending(format!("Checking on {host_name}..."))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_host::Fetched;
    use crate::ui::client::tests::{live_host, sent};

    const EOS_ID: &str = "000e11a3b2c4d5e6f708192a3b4c5d6e";

    #[test]
    fn older_host_without_capabilities_receives_no_o6_or_o10_requests() {
        let (mut app, commands) = live_host(&[], json!({}));
        match app.client_global_player_snapshots(Local::now(), false) {
            RemoteGlobalPlayers::Unavailable(msg) => assert!(msg.contains("needs a newer Ark Server Hub"), "{msg}"),
            _ => panic!("expected capability refusal"),
        }
        let err = app
            .client_start_survivor_investigation(EOS_ID, Some("one"), None, None, InvestigationScope::ClusterOrAll, Some("one"))
            .unwrap_err();
        assert!(err.contains("needs a newer Ark Server Hub"), "{err}");
        assert!(sent(&commands).is_empty(), "must never send unsupported host requests");
    }

    #[test]
    fn global_search_marks_expired_rosters_incomplete_and_prioritizes_unread_profiles() {
        let (mut app, commands) = live_host(&["players", "playerHistory"], json!({}));
        let now = Local::now();
        let RemoteGlobalPlayers::Ready { snapshots: first, .. } = app.client_global_player_snapshots(now, false) else {
            panic!("expected Ready");
        };
        let _ = sent(&commands);
        let ops = &mut app.client.as_mut().unwrap().player_ops;
        ops.pending_reads.clear();
        let body = json!({"profileId":"one", "state":"running", "players":[]});
        assert!(parse_roster_response(&body, "one", "host").unwrap().partial);
        let mut complete = body;
        complete["partial"] = json!(false);
        let roster = parse_roster_response(&complete, "one", "host").unwrap();
        assert!(!roster.partial);
        ops.rosters.insert(
            "one".into(),
            CachedRoster {
                at: Instant::now() - ROSTER_TTL,
                result: Ok(roster),
            },
        );
        let RemoteGlobalPlayers::Ready { snapshots, .. } = app.client_global_player_snapshots(now, false) else {
            panic!("expected Ready");
        };
        assert!(Arc::ptr_eq(&first[0].history, &snapshots[0].history));
        assert!(snapshots[0].reading.is_incomplete());
        assert!(snapshots[0].observed_at < now);
        let requests = sent(&commands);
        assert!(matches!(requests.last(), Some(Command::Read { operation: "players", .. })));
    }

    #[test]
    fn o6_remote_reads_validate_profile_ids_handle_partial_rosters_and_clear_on_host_switch() {
        let (mut app, commands) = live_host(&["playerHistory", "players"], json!({}));
        // Server "one" is Running, server "two" is Stopped -> expect history for both + roster only for "one".
        let first = app.client_global_player_snapshots(Local::now(), false);
        assert!(matches!(first, RemoteGlobalPlayers::Ready { loading_count: 3, .. }));
        let dispatched = sent(&commands);
        assert_eq!(dispatched.len(), 3);
        let mut keys = HashMap::new();
        for cmd in dispatched {
            let Command::Read { key, operation, path } = cmd else {
                panic!("expected Read command");
            };
            keys.insert(path, (key, operation));
        }
        assert!(keys.contains_key("/api/host/1/profiles/one/players/history"));
        assert!(keys.contains_key("/api/host/1/profiles/two/players/history"));
        assert!(keys.contains_key("/api/host/1/profiles/one/players"));
        assert!(
            !keys.contains_key("/api/host/1/profiles/two/players"),
            "stopped server skips roster read"
        );

        // Feed valid history for "one", mismatched profileId for "two", and partial roster for "one".
        {
            let mut view = lock(&app.client.as_ref().unwrap().session.view);
            let now = Instant::now();
            view.reads.insert(
                keys["/api/host/1/profiles/one/players/history"].0.clone(),
                Fetched {
                    at: now,
                    result: Ok(json!({
                        "profileId": "one",
                        "players": [{
                            "id": EOS_ID,
                            "name": "Rex",
                            "profile": "Bob",
                            "firstSeen": "2026-11-20T10:00:00Z",
                            "lastSeen": "2026-11-24T12:00:00Z",
                            "sessions": 4
                        }]
                    })),
                },
            );
            view.reads.insert(
                keys["/api/host/1/profiles/two/players/history"].0.clone(),
                Fetched {
                    at: now,
                    result: Ok(json!({
                        "profileId": "wrong-server",
                        "players": []
                    })),
                },
            );
            view.reads.insert(
                keys["/api/host/1/profiles/one/players"].0.clone(),
                Fetched {
                    at: now,
                    result: Ok(json!({
                        "profileId": "one",
                        "runningMap": "Ragnarok_WP",
                        "partial": true,
                        "players": [{"id": EOS_ID, "name": "Rex", "profile": "Bob"}]
                    })),
                },
            );
        }

        lock(&app.client.as_ref().unwrap().session.view).schedule.profiles.insert(
            "one".into(),
            (json!({}), json!({"clusterId": "not-opened-yet", "runningMap": null})),
        );
        let second = app.client_global_player_snapshots(Local::now(), false);
        let RemoteGlobalPlayers::Ready {
            snapshots,
            history_incomplete,
            loading_count,
            ..
        } = second
        else {
            panic!("expected Ready");
        };
        assert_eq!(loading_count, 0);
        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots[0].history.len(), 1);
        assert_eq!(snapshots[0].cluster, ClusterMembership::Cluster("not-opened-yet".into()));
        assert_eq!(snapshots[0].map, "Ragnarok_WP");
        assert_eq!(snapshots[0].online_players.len(), 1);
        assert!(snapshots[0].reading.is_incomplete(), "partial roster must be marked incomplete");
        assert_eq!(snapshots[1].reading, OnlineReading::Stopped);
        assert_eq!(
            history_incomplete.len(),
            1,
            "mismatched profileId recorded as partial history coverage"
        );
        assert!(history_incomplete[0].1.contains("different server"));

        // Host switch clears cached histories and triggers fresh reads.
        lock(&app.client.as_ref().unwrap().session.view).host_id = Some("different-host".into());
        let after_switch = app.client_global_player_snapshots(Local::now(), false);
        let RemoteGlobalPlayers::Ready { snapshots, .. } = after_switch else {
            panic!("expected Ready");
        };
        assert!(snapshots[0].history.is_empty(), "stale host history cleared on host switch");
        assert_eq!(sent(&commands).len(), 3);
    }

    #[test]
    fn o10_remote_investigation_sends_logical_ids_only_validates_reply_and_respects_cancel() {
        let (mut app, commands) = live_host(&["survivorInvestigate"], json!({}));
        let incident = NaiveDateTime::parse_from_str("2026-11-24 14:30", "%Y-%m-%d %H:%M").unwrap();
        app.client_start_survivor_investigation(
            EOS_ID,
            Some("one"),
            Some("two"),
            Some(incident),
            InvestigationScope::ClusterOrAll,
            Some("one"),
        )
        .unwrap();

        let dispatched = sent(&commands);
        assert_eq!(dispatched.len(), 1);
        let Command::Preview {
            key,
            operation,
            path,
            body,
        } = dispatched.into_iter().next().unwrap()
        else {
            panic!("expected Preview command");
        };
        assert_eq!(operation, "survivorInvestigate");
        assert_eq!(path, "/api/host/1/players/investigate");
        assert_eq!(body["eosId"], EOS_ID);
        assert_eq!(body["sourceProfileId"], "one");
        assert_eq!(body["destinationProfileId"], "two");
        assert_eq!(body["scope"], "cluster");
        assert!(body["incidentTimeUtc"].as_str().unwrap().ends_with('Z'));
        assert!(body.get("path").is_none() && body.get("folder").is_none());

        // Pending before reply arrives.
        assert!(matches!(
            app.client_poll_survivor_investigation(),
            RemoteInvestigationPoll::Pending(_)
        ));

        // Deliver a valid host report and verify safe parsing (including basename sanitization).
        lock(&app.client.as_ref().unwrap().session.view).reads.insert(
            key,
            Fetched {
                at: Instant::now(),
                result: Ok(json!({
                    "eosId": EOS_ID,
                    "accountNames": ["Rex"],
                    "survivorNames": ["Bob"],
                    "scannedAtUtc": "2026-11-24T15:00:00Z",
                    "timedOut": false,
                    "profilesChecked": 2,
                    "saveRootsChecked": 2,
                    "clusterRootsChecked": 1,
                    "backupRootsChecked": 2,
                    "archivesInspected": 3,
                    "unreadableArchives": 0,
                    "truncated": false,
                    "tribeFilesSeen": 1,
                    "liveProfiles": [{
                        "profileIds": ["one"],
                        "serverNames": ["The Island"],
                        "map": "TheIsland_WP",
                        "fileName": format!("/unexpected/dir/{EOS_ID}.arkprofile"),
                        "pathDiffers": true,
                        "kind": "active_arkprofile",
                        "sizeBytes": 128,
                        "modifiedUtc": "2026-11-24T14:20:00Z",
                        "serverRunning": false,
                        "saveInProgress": false
                    }],
                    "transferClues": [],
                    "candidates": [{
                        "profileId": "one",
                        "serverName": "The Island",
                        "map": "TheIsland_WP",
                        "clusterId": "alpha",
                        "source": "world_backup",
                        "archiveName": "TheIsland_WP_24.11.2026_14.00.00.zip",
                        "entryName": format!("{EOS_ID}.arkprofile"),
                        "entrySizeBytes": 256,
                        "archiveSizeBytes": 1024,
                        "profileCrc32": "DEADBEEF",
                        "timestampUtc": "2026-11-24T14:00:00Z",
                        "manual": false,
                        "relevance": "expected_source",
                        "selectionReason": "Matches expected source map",
                        "elapsedText": "1h ago",
                        "progressNote": "Progress saved after may be absent."
                    }],
                    "uncertainLeads": [],
                    "timeline": [{
                        "timestampUtc": "2026-11-24T14:00:00Z",
                        "layer": "survivor",
                        "serverName": "The Island",
                        "summary": "World backup (256 B)",
                        "detail": "TheIsland_WP_24.11.2026_14.00.00.zip"
                    }],
                    "issues": [],
                    "readiness": {"blocked": false, "blockers": []}
                })),
            },
        );

        let RemoteInvestigationPoll::Done(report) = app.client_poll_survivor_investigation() else {
            panic!("expected Done report");
        };
        assert_eq!(report.remote_host.as_deref(), Some("Box"));
        assert_eq!(report.candidates.len(), 1);
        assert_eq!(report.candidates[0].profile_crc32.as_deref(), Some("deadbeef"));
        assert_eq!(report.live_profiles.len(), 1);
        assert_eq!(report.live_profiles[0].path, PathBuf::from(format!("{EOS_ID}.arkprofile")));
        assert!(report.live_profiles[0].path_differs_note.is_some());
        assert!(!report.readiness.is_blocked());

        // Start a second scan and cancel before reply -> poll returns Idle even if a late reply arrives.
        app.client_start_survivor_investigation(EOS_ID, None, None, None, InvestigationScope::AllLocalServers, None)
            .unwrap();
        let Command::Preview { key: key2, .. } = sent(&commands).into_iter().next().unwrap() else {
            panic!("expected Preview");
        };
        app.client_cancel_survivor_investigation();
        lock(&app.client.as_ref().unwrap().session.view).reads.insert(
            key2,
            Fetched {
                at: Instant::now(),
                result: Ok(json!({"eosId": EOS_ID})),
            },
        );
        assert!(matches!(app.client_poll_survivor_investigation(), RemoteInvestigationPoll::Idle));
    }

    #[test]
    fn permission_revocation_and_profile_removal_clear_caches_and_reject_late_replies() {
        let (mut app, commands) = live_host(&["playerHistory", "players", "survivorInvestigate"], json!({}));

        // Trigger initial O6 reads and fulfill them.
        let _ = app.client_global_player_snapshots(Local::now(), false);
        let initial = sent(&commands);
        assert_eq!(initial.len(), 3);
        {
            let mut view = lock(&app.client.as_ref().unwrap().session.view);
            let now = Instant::now();
            for cmd in initial {
                let Command::Read { key, path, .. } = cmd else {
                    panic!("expected Read");
                };
                let body = if path.ends_with("/one/players/history") {
                    json!({
                        "profileId": "one",
                        "players": [{"id": EOS_ID, "name": "Rex", "profile": "Bob", "sessions": 3}]
                    })
                } else if path.ends_with("/two/players/history") {
                    json!({
                        "profileId": "two",
                        "players": [{"id": EOS_ID, "name": "RexTwo", "profile": "BobTwo", "sessions": 2}]
                    })
                } else {
                    json!({
                        "profileId": "one",
                        "partial": false,
                        "players": [{"id": EOS_ID, "name": "Rex", "profile": "Bob"}]
                    })
                };
                view.reads.insert(key, Fetched { at: now, result: Ok(body) });
            }
        }
        let RemoteGlobalPlayers::Ready { snapshots, .. } = app.client_global_player_snapshots(Local::now(), false) else {
            panic!("expected Ready");
        };
        assert_eq!(snapshots[0].history.len(), 1);
        assert_eq!(snapshots[1].history.len(), 1);
        assert_eq!(snapshots[0].online_players.len(), 1);

        // 1. Revoke `playerHistory` while keeping `players` -> cached histories must clear immediately.
        lock(&app.client.as_ref().unwrap().session.view)
            .operations
            .as_object_mut()
            .unwrap()
            .remove("playerHistory");
        let RemoteGlobalPlayers::Ready {
            snapshots,
            history_incomplete,
            ..
        } = app.client_global_player_snapshots(Local::now(), false)
        else {
            panic!("expected Ready with players only");
        };
        assert!(snapshots.iter().all(|s| s.history.is_empty()), "revoked histories cleared");
        assert_eq!(snapshots[0].online_players.len(), 1, "permitted roster still kept");
        assert!(!history_incomplete.is_empty());

        // 2. Revoke `players` too -> returns Unavailable and clears remaining cached rosters.
        lock(&app.client.as_ref().unwrap().session.view)
            .operations
            .as_object_mut()
            .unwrap()
            .remove("players");
        assert!(matches!(
            app.client_global_player_snapshots(Local::now(), false),
            RemoteGlobalPlayers::Unavailable(_)
        ));
        assert!(app.client.as_ref().unwrap().player_ops.rosters.is_empty());

        // 3. Re-enable reads, start in-flight requests, then remove server "two" from mirror -> pending read pruned immediately.
        {
            let mut view = lock(&app.client.as_ref().unwrap().session.view);
            let ops = view.operations.as_object_mut().unwrap();
            ops.insert("playerHistory".into(), json!(1));
            ops.insert("players".into(), json!(1));
        }
        let _ = app.client_global_player_snapshots(Local::now(), false);
        let _ = sent(&commands);
        assert_eq!(app.client.as_ref().unwrap().player_ops.pending_reads.len(), 3);
        app.engine.config().servers.retain(|s| s.endpoint != "two");
        let RemoteGlobalPlayers::Ready {
            snapshots, loading_count, ..
        } = app.client_global_player_snapshots(Local::now(), false)
        else {
            panic!("expected Ready");
        };
        assert_eq!(snapshots.len(), 1, "removed/hidden profile omitted");
        assert_eq!(loading_count, 2, "pending read for removed profile pruned immediately");

        // 4. O10: start investigation, revoke `survivorInvestigate`, deliver late reply -> poll must reject it.
        app.client_start_survivor_investigation(EOS_ID, Some("one"), None, None, InvestigationScope::AllLocalServers, None)
            .unwrap();
        let Command::Preview { key, .. } = sent(&commands).into_iter().next().unwrap() else {
            panic!("expected Preview");
        };
        {
            let mut view = lock(&app.client.as_ref().unwrap().session.view);
            view.operations.as_object_mut().unwrap().remove("survivorInvestigate");
            view.reads.insert(
                key,
                Fetched {
                    at: Instant::now(),
                    result: Ok(json!({"eosId": EOS_ID})),
                },
            );
        }
        assert!(
            matches!(app.client_poll_survivor_investigation(), RemoteInvestigationPoll::Idle),
            "late O10 reply must be rejected after capability revocation"
        );
        assert!(app.client.as_ref().unwrap().player_ops.pending_investigation.is_none());
    }

    #[test]
    fn o6_reads_use_unique_keys_and_reject_stale_replies_across_refresh_timeout_and_sent_at() {
        let (mut app, commands) = live_host(&["playerHistory", "players"], json!({}));

        // 1. Initial reads are dispatched with unique per-request keys.
        let _ = app.client_global_player_snapshots(Local::now(), false);
        let first_batch: HashMap<String, String> = sent(&commands)
            .into_iter()
            .map(|cmd| {
                let Command::Read { key, path, .. } = cmd else {
                    panic!("expected Read");
                };
                (path, key)
            })
            .collect();
        let old_one_hist = first_batch["/api/host/1/profiles/one/players/history"].clone();
        let old_one_roster = first_batch["/api/host/1/profiles/one/players"].clone();

        // 2. Force refresh drops old pending reads and dispatches brand-new unique keys.
        let _ = app.client_global_player_snapshots(Local::now(), true);
        let second_batch: HashMap<String, String> = sent(&commands)
            .into_iter()
            .map(|cmd| {
                let Command::Read { key, path, .. } = cmd else {
                    panic!("expected Read");
                };
                (path, key)
            })
            .collect();
        let new_one_hist = second_batch["/api/host/1/profiles/one/players/history"].clone();
        let new_one_roster = second_batch["/api/host/1/profiles/one/players"].clone();
        assert_ne!(old_one_hist, new_one_hist, "refresh must issue a new unique history key");
        assert_ne!(old_one_roster, new_one_roster, "refresh must issue a new unique roster key");

        // Late reply for pre-refresh keys must be ignored and swept from view.reads.
        {
            let mut view = lock(&app.client.as_ref().unwrap().session.view);
            let now = Instant::now();
            view.reads.insert(
                old_one_hist.clone(),
                Fetched {
                    at: now,
                    result: Ok(json!({
                        "profileId": "one",
                        "players": [{"id": EOS_ID, "name": "StalePreRefresh", "profile": "Old", "sessions": 1}]
                    })),
                },
            );
            view.reads.insert(
                old_one_roster.clone(),
                Fetched {
                    at: now,
                    result: Ok(json!({
                        "profileId": "one",
                        "partial": false,
                        "players": [{"id": EOS_ID, "name": "StalePreRefresh", "profile": "Old"}]
                    })),
                },
            );
        }
        let RemoteGlobalPlayers::Ready {
            snapshots, loading_count, ..
        } = app.client_global_player_snapshots(Local::now(), false)
        else {
            panic!("expected Ready");
        };
        assert_eq!(loading_count, 3, "refreshed reads must still be pending");
        assert!(snapshots[0].history.is_empty(), "stale pre-refresh history must not be applied");
        assert!(
            snapshots[0].online_players.is_empty(),
            "stale pre-refresh roster must not be applied"
        );
        {
            let view = lock(&app.client.as_ref().unwrap().session.view);
            assert!(!view.reads.contains_key(&old_one_hist), "orphan pre-refresh history key swept");
            assert!(!view.reads.contains_key(&old_one_roster), "orphan pre-refresh roster key swept");
        }

        // 3. Sent-at guard: a Fetched older than meta.sent_at on the active key is discarded as stale.
        let future_sent_at = Instant::now() + Duration::from_secs(5);
        app.client
            .as_mut()
            .unwrap()
            .player_ops
            .pending_reads
            .get_mut(&new_one_hist)
            .unwrap()
            .sent_at = future_sent_at;
        lock(&app.client.as_ref().unwrap().session.view).reads.insert(
            new_one_hist.clone(),
            Fetched {
                at: Instant::now(),
                result: Ok(json!({
                    "profileId": "one",
                    "players": [{"id": EOS_ID, "name": "TooOldTimestamp", "profile": "Old", "sessions": 1}]
                })),
            },
        );
        let RemoteGlobalPlayers::Ready {
            snapshots, loading_count, ..
        } = app.client_global_player_snapshots(Local::now(), false)
        else {
            panic!("expected Ready");
        };
        assert_eq!(loading_count, 3, "stale-timestamp reply must not complete pending read");
        assert!(snapshots[0].history.is_empty(), "stale-timestamp history must be rejected");
        assert!(
            !lock(&app.client.as_ref().unwrap().session.view).reads.contains_key(&new_one_hist),
            "stale-timestamp entry must be removed from view.reads"
        );

        // 4. Timeout expiration drops the pending read, caches a timeout error, and ignores late replies
        // even after a subsequent refresh starts a new request.
        let expired_at = Instant::now()
            .checked_sub(READ_TIMEOUT + Duration::from_secs(1))
            .expect("monotonic clock supports timeout offset");
        app.client
            .as_mut()
            .unwrap()
            .player_ops
            .pending_reads
            .get_mut(&new_one_hist)
            .unwrap()
            .sent_at = expired_at;
        let RemoteGlobalPlayers::Ready {
            history_incomplete,
            loading_count,
            ..
        } = app.client_global_player_snapshots(Local::now(), false)
        else {
            panic!("expected Ready");
        };
        assert_eq!(loading_count, 2, "timed-out history read removed from pending_reads");
        assert!(
            history_incomplete.iter().any(|(_, msg)| msg.contains("Timed out")),
            "timeout must be surfaced in history_incomplete: {history_incomplete:?}"
        );

        // Refresh after timeout allocates a third unique key; late reply to timed-out key is ignored.
        let _ = app.client_global_player_snapshots(Local::now(), true);
        let third_batch: HashMap<String, String> = sent(&commands)
            .into_iter()
            .map(|cmd| {
                let Command::Read { key, path, .. } = cmd else {
                    panic!("expected Read");
                };
                (path, key)
            })
            .collect();
        let retry_one_hist = third_batch["/api/host/1/profiles/one/players/history"].clone();
        assert_ne!(new_one_hist, retry_one_hist);
        {
            let mut view = lock(&app.client.as_ref().unwrap().session.view);
            view.reads.insert(
                new_one_hist.clone(),
                Fetched {
                    at: Instant::now(),
                    result: Ok(json!({
                        "profileId": "one",
                        "players": [{"id": EOS_ID, "name": "LateTimedOut", "profile": "Old", "sessions": 1}]
                    })),
                },
            );
        }
        let RemoteGlobalPlayers::Ready { snapshots, .. } = app.client_global_player_snapshots(Local::now(), false) else {
            panic!("expected Ready");
        };
        assert!(
            snapshots[0].history.is_empty(),
            "late reply to timed-out read must never poison subsequent refresh"
        );
        assert!(
            !lock(&app.client.as_ref().unwrap().session.view).reads.contains_key(&new_one_hist),
            "late timed-out key swept from view.reads"
        );
    }

    #[test]
    fn o10_parser_honors_blocked_timed_out_truncated_and_unreadable_without_blockers() {
        let base_report = || {
            json!({
                "eosId": EOS_ID,
                "accountNames": ["Rex"],
                "survivorNames": ["Bob"],
                "scannedAtUtc": "2026-11-24T15:00:00Z",
                "timedOut": false,
                "profilesChecked": 1,
                "saveRootsChecked": 1,
                "clusterRootsChecked": 0,
                "backupRootsChecked": 1,
                "archivesInspected": 1,
                "unreadableArchives": 0,
                "truncated": false,
                "tribeFilesSeen": 0,
                "liveProfiles": [],
                "transferClues": [],
                "candidates": [],
                "uncertainLeads": [],
                "timeline": [],
                "issues": [],
                "readiness": {"blocked": false, "blockers": []}
            })
        };

        // Baseline clean report is unblocked.
        let clean = parse_investigation_report(&base_report(), EOS_ID, "Box").unwrap();
        assert!(!clean.readiness.is_blocked());

        // 1. readiness.blocked == true with empty blockers array must still block readiness.
        let mut blocked_only = base_report();
        blocked_only["readiness"]["blocked"] = json!(true);
        let parsed = parse_investigation_report(&blocked_only, EOS_ID, "Box").unwrap();
        assert!(
            parsed.readiness.is_blocked(),
            "readiness.blocked=true must block even with empty blockers"
        );

        // 2. timedOut == true with empty blockers and blocked == false must block readiness.
        let mut timed_out = base_report();
        timed_out["timedOut"] = json!(true);
        let parsed = parse_investigation_report(&timed_out, EOS_ID, "Box").unwrap();
        assert!(parsed.timed_out);
        assert!(parsed.readiness.is_blocked(), "timedOut=true must block even with empty blockers");

        // 3. truncated == true with empty blockers and blocked == false must block readiness.
        let mut truncated = base_report();
        truncated["truncated"] = json!(true);
        let parsed = parse_investigation_report(&truncated, EOS_ID, "Box").unwrap();
        assert!(parsed.truncated);
        assert!(parsed.readiness.is_blocked(), "truncated=true must block even with empty blockers");

        // 4. unreadableArchives > 0 with empty blockers and blocked == false must block readiness.
        let mut unreadable_count = base_report();
        unreadable_count["unreadableArchives"] = json!(2);
        let parsed = parse_investigation_report(&unreadable_count, EOS_ID, "Box").unwrap();
        assert_eq!(parsed.unreadable_archives, 2);
        assert!(
            parsed.readiness.is_blocked(),
            "unreadableArchives>0 must block even with empty blockers"
        );

        // 5. unreadable source issue with unreadableArchives == 0 and empty blockers must block readiness.
        let mut unreadable_issue = base_report();
        unreadable_issue["issues"] = json!([{
            "scope": "The Island",
            "kind": "unreadable",
            "detail": "Archive central directory could not be read"
        }]);
        let parsed = parse_investigation_report(&unreadable_issue, EOS_ID, "Box").unwrap();
        assert!(
            parsed.readiness.is_blocked(),
            "unreadable issue must block even with empty blockers"
        );
    }

    #[test]
    fn connected_search_resolves_active_map_and_cluster_before_opening_profiles_without_extra_queries() {
        let (mut app, commands) = live_host(&["playerHistory"], json!({}));
        // Populate schedule metadata for both profiles (neither has cluster_id loaded in view.settings).
        {
            let mut view = lock(&app.client.as_ref().unwrap().session.view);
            view.schedule.profiles.insert(
                "one".into(),
                (json!({}), json!({"clusterId": "live-alpha", "runningMap": "ScorchedEarth_WP"})),
            );
            view.schedule
                .profiles
                .insert("two".into(), (json!({}), json!({"clusterId": "", "runningMap": null})));
        }
        // Unsaved local draft edits in the client mirror must never override host metadata.
        {
            let mut config = app.engine.config();
            config.servers[0].map = "LocalDraftMap_WP".into();
            config.servers[0].cluster_id = "local-draft-cluster".into();
        }

        let RemoteGlobalPlayers::Ready { snapshots, .. } = app.client_global_player_snapshots(Local::now(), false) else {
            panic!("expected Ready");
        };
        assert_eq!(snapshots[0].map, "ScorchedEarth_WP");
        assert_eq!(snapshots[0].cluster, ClusterMembership::Cluster("live-alpha".into()));
        assert_eq!(snapshots[1].map, "Ragnarok_WP");
        assert_eq!(snapshots[1].cluster, ClusterMembership::Unclustered);

        // Must issue only bounded playerHistory reads (never ?include=settings or unsupported roster reads).
        let dispatched = sent(&commands);
        assert_eq!(dispatched.len(), 2);
        for cmd in &dispatched {
            let Command::Read { operation, path, .. } = cmd else {
                panic!("expected Read");
            };
            assert_eq!(*operation, "playerHistory");
            assert!(!path.contains("include=settings"), "must never fetch full profile settings: {path}");
        }

        // If host explicitly reports null clusterId (guessed run), do not fall back to history or opened settings.
        {
            let mut view = lock(&app.client.as_ref().unwrap().session.view);
            view.schedule
                .profiles
                .insert("one".into(), (json!({}), json!({"clusterId": null, "runningMap": null})));
            for cmd in dispatched {
                let Command::Read { key, path, .. } = cmd else { continue };
                let body = if path.ends_with("/one/players/history") {
                    json!({"profileId": "one", "clusterId": "stale-from-history", "players": []})
                } else {
                    json!({"profileId": "two", "clusterId": "from-history", "players": []})
                };
                view.reads.insert(
                    key,
                    Fetched {
                        at: Instant::now(),
                        result: Ok(body),
                    },
                );
            }
        }
        let RemoteGlobalPlayers::Ready { snapshots, .. } = app.client_global_player_snapshots(Local::now(), false) else {
            panic!("expected Ready");
        };
        assert_eq!(
            snapshots[0].cluster,
            ClusterMembership::Unknown,
            "explicit null clusterId in schedule must stay Unknown"
        );
        assert_eq!(
            snapshots[0].map, "TheIsland_WP",
            "host_copy configured map used when no active runningMap exists, ignoring local draft"
        );
    }

    #[test]
    fn opening_a_legacy_profile_does_not_prove_running_cluster_membership() {
        let (mut app, _commands) = live_host(&["playerHistory"], json!({}));
        {
            let link = app.client.as_mut().unwrap();
            link.host_copy.get_mut("one").unwrap().cluster_id = "next-start".into();
            let mut view = lock(&link.session.view);
            view.schedule
                .profiles
                .insert("one".into(), (json!({}), json!({"clusterId": "next-start"})));
            view.settings.get_mut("one").unwrap()["settings"]["launch_and_map"]["cluster_id"] = json!("next-start");
        }
        app.engine.config().servers[0].cluster_id = "unsaved-draft".into();
        for (state, expected) in [
            (State::Starting, ClusterMembership::Unknown),
            (State::Running, ClusterMembership::Unknown),
            (State::Stopping, ClusterMembership::Unknown),
            (State::Stopped, ClusterMembership::Cluster("next-start".into())),
        ] {
            app.engine.live()[0].state = state;
            let RemoteGlobalPlayers::Ready { snapshots, .. } = app.client_global_player_snapshots(Local::now(), false) else {
                panic!("expected Ready");
            };
            assert_eq!(snapshots[0].cluster, expected, "{state:?}");
        }
    }

    #[test]
    fn connected_search_uses_history_membership_and_keeps_older_unopened_profiles_unknown() {
        let (mut app, commands) = live_host(&["playerHistory"], json!({}));
        // Beta 3 schedule grants carry configured values without any active map.
        // Only "one" gets better membership evidence from player history.
        {
            let mut view = lock(&app.client.as_ref().unwrap().session.view);
            view.schedule
                .profiles
                .insert("one".into(), (json!({}), json!({"clusterId": "configured"})));
            view.schedule.profiles.insert("two".into(), (json!({}), json!({"clusterId": ""})));
        }
        let _ = app.client_global_player_snapshots(Local::now(), false);
        let dispatched = sent(&commands);
        assert_eq!(dispatched.len(), 2);
        {
            let mut view = lock(&app.client.as_ref().unwrap().session.view);
            let now = Instant::now();
            for cmd in dispatched {
                let Command::Read { key, path, .. } = cmd else { continue };
                let body = if path.ends_with("/one/players/history") {
                    json!({
                        "profileId": "one",
                        "map": "Aberration_WP",
                        "runningMap": "Aberration_WP",
                        "clusterId": "live-hist",
                        "players": []
                    })
                } else {
                    json!({
                        "profileId": "two",
                        "players": []
                    })
                };
                view.reads.insert(key, Fetched { at: now, result: Ok(body) });
            }
        }

        let RemoteGlobalPlayers::Ready { snapshots, .. } = app.client_global_player_snapshots(Local::now(), false) else {
            panic!("expected Ready");
        };
        assert_eq!(snapshots[0].map, "Aberration_WP");
        assert_eq!(snapshots[0].cluster, ClusterMembership::Cluster("live-hist".into()));
        assert_eq!(
            snapshots[1].cluster,
            ClusterMembership::Unknown,
            "unopened profile on older host must stay Unknown rather than Unclustered"
        );

        // When server "one" stops, stale active runningMap and cluster from its earlier running history must not persist.
        app.engine.live()[0].state = State::Stopped;
        let RemoteGlobalPlayers::Ready { snapshots, .. } = app.client_global_player_snapshots(Local::now(), false) else {
            panic!("expected Ready");
        };
        assert_eq!(snapshots[0].map, "TheIsland_WP");
        assert_eq!(snapshots[0].cluster, ClusterMembership::Unknown);
    }
}
