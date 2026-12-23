//! O10 read-only lost character investigation workflow.
//!
//! Scans real cross-profile save roots, cluster transfer folders, per-player backups and world
//! backups on a background worker without mutating, renaming or deleting any server or player
//! files. Keeps account identity (EOS ID), survivor identity (`.arkprofile` and in-game name),
//! tribe files (`.arktribe` / `.arktributetribe`) and cluster transfer clues strictly distinct.

use crate::background::Background;
use crate::backup::{self, listing_base, owner_of, PLAYER_FOLDER};
use crate::banlist::{valid_id, ID_HELP};
use crate::config::{HistoryEntry, Server};
use crate::engine::{active_data_profile, same_folder, Live, State};
use crate::launch;
use crate::paths::{is_reparse, open_scan_dir, valid_transfer_component, ScanDir};
use crate::ui::theme::{
    banner, busy_line, card, card_title, chip, entry_row, map_name, no_faster, pill, plural, primary, scale, when_text, BAD, GOOD, LINK,
    MUTED, TEXT, WARN,
};
use chrono::{DateTime, Local, NaiveDateTime};
use eframe::egui::{self, RichText, Ui};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

mod recovery;

/// Maximum world backup archives scanned per deduplicated backup root so slow shares stay bounded.
const MAX_WORLD_ARCHIVES_PER_ROOT: usize = 200;
/// Maximum per-player backup archives scanned per deduplicated backup root.
const MAX_PLAYER_ARCHIVES_PER_ROOT: usize = 200;
/// Maximum verified backup candidates collected per investigation.
const MAX_CANDIDATES: usize = 250;
/// Maximum uncertain leads collected per investigation.
const MAX_LEADS: usize = 200;
/// Maximum uncertain leads collected from a single archive.
const MAX_LEADS_PER_ARCHIVE: usize = 32;
/// Maximum coverage issues collected per investigation.
const MAX_ISSUES: usize = 100;
/// Maximum directory entries inspected per live save or cluster folder.
const MAX_DIR_ENTRIES: usize = 50_000;
/// Maximum ZIP central-directory entries inspected per archive.
const MAX_ZIP_ENTRIES: usize = 500_000;
/// Maximum uncompressed profile bytes streamed for exact CRC-32 verification.
const MAX_PROFILE_VERIFY_BYTES: u64 = 64 * 1024 * 1024;
/// Uncompressed size above which the compression ratio guard applies.
const EXPANSION_CHECK_THRESHOLD: u64 = 1024 * 1024;
/// Maximum allowed uncompressed-to-compressed ratio for large profile entries.
const MAX_PROFILE_EXPANSION_RATIO: u64 = 1_000;

/// Which profiles to include in an investigation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::ui) enum InvestigationScope {
    #[default]
    ClusterOrAll,
    AllLocalServers,
}

impl InvestigationScope {
    fn label(self, remote: bool) -> &'static str {
        match self {
            Self::ClusterOrAll => "Selected cluster (or all if unclustered)",
            Self::AllLocalServers if remote => "All servers on this host",
            Self::AllLocalServers => "All local servers",
        }
    }
}

/// Immutable snapshot of one local server profile captured under short engine locks.
#[derive(Clone)]
pub(super) struct ProfileTarget {
    pub(super) endpoint: String,
    pub(super) name: String,
    pub(super) map: String,
    pub(super) cluster_id: String,
    pub(super) invalid_cluster_id: bool,
    pub(super) live_state: State,
    pub(super) roster_uncertain: bool,
    pub(super) online_now: bool,
    pub(super) online_account: String,
    pub(super) online_survivor: String,
    pub(super) history_entry: Option<HistoryEntry>,
    pub(super) configured_saves: Option<PathBuf>,
    pub(super) active_saves: Option<PathBuf>,
    pub(super) configured_cluster_dir: Option<PathBuf>,
    pub(super) active_cluster_dir: Option<PathBuf>,
    pub(super) configured_backups: Option<PathBuf>,
    pub(super) active_backups: Option<PathBuf>,
    install: PathBuf,
    pub(super) backup_base: Option<PathBuf>,
    pub(super) run_resolution_error: Option<String>,
}

impl ProfileTarget {
    /// Captures immutable profile paths and run evidence for `eos_id` without touching disk.
    pub(super) fn capture(server: &Server, live: Option<&Live>, eos_id: &str) -> Self {
        let live_state = live.map_or(State::Stopped, |l| l.state);
        let roster_uncertain = live.is_some_and(|l| l.state != State::Running || !l.has_fresh_roster());
        let online_entry = live
            .filter(|l| l.state != State::Stopped)
            .and_then(|l| l.players.iter().find(|p| p.id.eq_ignore_ascii_case(eos_id)));
        let history_entry = server.history.iter().find(|h| h.id.eq_ignore_ascii_case(eos_id)).cloned();

        let has_folder = !server.folder.trim().is_empty();
        let has_backup_dir = !server.backup_dir.trim().is_empty();

        let configured_saves = (has_folder && server.safe_map()).then(|| server.saves_dir());
        let configured_backups = (has_folder || has_backup_dir).then(|| server.backups_dir());
        let configured_cluster_dir = cluster_transfer_dir(server, None);

        let (active_profile, run_resolution_error) = match live {
            Some(entry) => match active_data_profile(server, entry) {
                Ok(active) => (active, None),
                Err(why) => (None, Some(why)),
            },
            None => (None, None),
        };

        let active_binds = live.and_then(Live::active_binds).cloned();
        let effective_server = active_profile.as_ref().unwrap_or(server);
        let launched = active_binds.unwrap_or_else(|| launch::effective(effective_server));
        let raw_cluster_id = if !launched.cluster_id.trim().is_empty() {
            launched.cluster_id.trim()
        } else {
            effective_server.cluster_id.trim()
        };
        let invalid_cluster_id = !raw_cluster_id.is_empty() && !launch::valid_cluster_id(raw_cluster_id);
        let cluster_id = launch::cluster_place_of(launched.clone(), effective_server).0;
        let eff_has_folder = !effective_server.folder.trim().is_empty();
        let eff_has_backup = !effective_server.backup_dir.trim().is_empty();

        let active_saves = if run_resolution_error.is_some() {
            None
        } else {
            (eff_has_folder && effective_server.safe_map()).then(|| effective_server.saves_dir())
        };
        let active_backups = if run_resolution_error.is_some() {
            None
        } else {
            (eff_has_folder || eff_has_backup).then(|| effective_server.backups_dir())
        };
        let active_cluster_dir = if run_resolution_error.is_some() {
            None
        } else {
            cluster_transfer_dir(effective_server, Some(launched))
        };
        let backup_base = (eff_has_folder || eff_has_backup).then(|| listing_base(effective_server).to_path_buf());

        Self {
            endpoint: server.endpoint.clone(),
            name: server.name.clone(),
            map: effective_server.map.clone(),
            cluster_id,
            invalid_cluster_id,
            live_state,
            roster_uncertain,
            online_now: online_entry.is_some(),
            online_account: online_entry.map(|p| p.name.clone()).unwrap_or_default(),
            online_survivor: online_entry.map(|p| p.profile.clone()).unwrap_or_default(),
            history_entry,
            configured_saves,
            active_saves,
            configured_cluster_dir,
            active_cluster_dir,
            configured_backups,
            active_backups,
            install: PathBuf::from(&effective_server.folder),
            backup_base,
            run_resolution_error,
        }
    }

    pub(super) fn is_running_or_transitional(&self) -> bool {
        matches!(self.live_state, State::Starting | State::Running | State::Stopping)
    }

    pub(super) fn saves_path_differs(&self) -> bool {
        match (&self.active_saves, &self.configured_saves) {
            (Some(a), Some(c)) => a != c,
            _ => false,
        }
    }

    pub(super) fn cluster_path_differs(&self) -> bool {
        match (&self.active_cluster_dir, &self.configured_cluster_dir) {
            (Some(a), Some(c)) => a != c,
            _ => false,
        }
    }

    pub(super) fn backups_path_differs(&self) -> bool {
        match (&self.active_backups, &self.configured_backups) {
            (Some(a), Some(c)) => a != c,
            _ => false,
        }
    }
}

// Use the effective cluster on the captured run, including launch-line overrides.
// The sidebar selection is only a fallback when neither transfer endpoint was named.
pub(super) fn retain_transfer_cluster(
    profiles: &mut Vec<ProfileTarget>,
    source: Option<&str>,
    destination: Option<&str>,
    sidebar: Option<&str>,
) {
    let cluster = source
        .or(destination)
        .or(sidebar)
        .and_then(|id| profiles.iter().find(|p| p.endpoint == id))
        .map(|p| p.cluster_id.trim().to_owned())
        .filter(|id| !id.is_empty());
    if let Some(cluster) = cluster {
        profiles.retain(|p| {
            p.cluster_id.trim().eq_ignore_ascii_case(&cluster)
                || source == Some(p.endpoint.as_str())
                || destination == Some(p.endpoint.as_str())
        });
    }
}

pub(super) use crate::backup::investigation::backup_claims;

fn cluster_transfer_dir(server: &Server, active_binds: Option<launch::Effective>) -> Option<PathBuf> {
    let (cluster_id, base) = match active_binds {
        Some(binds) => launch::cluster_place_of(binds, server),
        None => launch::cluster_place(server),
    };
    if cluster_id.trim().is_empty() || !launch::valid_cluster_id(&cluster_id) || base.as_os_str().is_empty() {
        return None;
    }
    Some(base.join("clusters").join(cluster_id))
}

/// Request snapshot sent to the read-only investigation worker.
#[derive(Clone)]
pub(super) struct InvestigationRequest {
    pub(super) eos_id: String,
    pub(super) known_names: Vec<String>,
    pub(super) source_endpoint: Option<String>,
    pub(super) destination_endpoint: Option<String>,
    pub(super) incident_time: Option<NaiveDateTime>,
    pub(super) profiles: Vec<ProfileTarget>,
    pub(super) backup_claims: backup::investigation::BackupClaims,
    pub(super) requested_at: DateTime<Local>,
}

/// Coverage or I/O problem observed during read-only inspection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::ui) enum SourceIssueKind {
    UnverifiedRun,
    Unreachable,
    SymlinkSkipped,
    Unreadable,
    RunningOrLocked,
    SaveJournal,
    Truncated,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::ui) struct SourceIssue {
    pub(in crate::ui) scope: String,
    pub(in crate::ui) path: Option<PathBuf>,
    pub(in crate::ui) kind: SourceIssueKind,
    pub(in crate::ui) detail: String,
}

/// Live profile file observed in a server's save root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::ui) struct LiveProfileFinding {
    pub(in crate::ui) local_revision: Option<backup::ArchiveStamp>,
    pub(in crate::ui) endpoints: Vec<String>,
    pub(in crate::ui) server_names: Vec<String>,
    pub(in crate::ui) map: String,
    pub(in crate::ui) path: PathBuf,
    pub(in crate::ui) configured_differs: Option<PathBuf>,
    pub(in crate::ui) path_differs_note: Option<String>,
    pub(in crate::ui) kind: LiveProfileKind,
    pub(in crate::ui) size: u64,
    pub(in crate::ui) modified: Option<DateTime<Local>>,
    pub(in crate::ui) server_running: bool,
    pub(in crate::ui) save_in_progress: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::ui) enum LiveProfileKind {
    ActiveArkProfile,
    GameBackupProfileBak,
}

/// Clue found inside a deduplicated cluster transfer folder.
#[derive(Clone, Debug)]
pub(in crate::ui) struct TransferClue {
    pub(in crate::ui) cluster_id: String,
    pub(in crate::ui) server_names: Vec<String>,
    pub(in crate::ui) folder: PathBuf,
    pub(in crate::ui) configured_differs: Option<PathBuf>,
    pub(in crate::ui) path_differs_note: Option<String>,
    pub(in crate::ui) file_name: String,
    pub(in crate::ui) size: u64,
    pub(in crate::ui) modified: Option<DateTime<Local>>,
    pub(in crate::ui) any_server_running: bool,
}

/// Origin of a verified backup candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::ui) enum CandidateSource {
    PlayerBackup,
    WorldBackup,
}

impl CandidateSource {
    pub(in crate::ui) fn label(self) -> &'static str {
        match self {
            Self::PlayerBackup => "Player profile backup",
            Self::WorldBackup => "World backup",
        }
    }
}

/// Relevance tier relative to the operator's expected source and destination maps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::ui) enum MapRelevance {
    ExpectedSource = 0,
    ExpectedDestination = 1,
    SameCluster = 2,
    OtherMap = 3,
}

/// Verified restore candidate: exact `<eos_id>.arkprofile` in a readable, verified archive.
#[derive(Clone, Debug)]
pub(in crate::ui) struct BackupCandidate {
    pub(in crate::ui) endpoint: String,
    pub(in crate::ui) server_name: String,
    pub(in crate::ui) map: String,
    pub(in crate::ui) cluster_id: String,
    pub(in crate::ui) source: CandidateSource,
    pub(in crate::ui) archive_path: PathBuf,
    pub(in crate::ui) entry_name: String,
    pub(in crate::ui) entry_size: u64,
    pub(in crate::ui) archive_size: u64,
    pub(in crate::ui) archive_stamp: Option<backup::ArchiveStamp>,
    pub(in crate::ui) recovery_revision: Option<String>,
    pub(in crate::ui) profile_crc32: Option<String>,
    pub(in crate::ui) timestamp: Option<DateTime<Local>>,
    pub(in crate::ui) manual: bool,
    pub(in crate::ui) relevance: MapRelevance,
    pub(in crate::ui) selection_reason: String,
    pub(in crate::ui) elapsed_text: String,
    pub(in crate::ui) progress_note: String,
}

/// Unverified or non-exact clue kept strictly separate from verified restore candidates.
#[derive(Clone, Debug)]
pub(in crate::ui) struct UncertainLead {
    pub(in crate::ui) server_name: String,
    pub(in crate::ui) map: String,
    pub(in crate::ui) archive_path: PathBuf,
    pub(in crate::ui) entry_name: String,
    pub(in crate::ui) timestamp: Option<DateTime<Local>>,
    pub(in crate::ui) reason: String,
}

/// Identity layer badge for timeline clarity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::ui) enum IdentityLayer {
    Account,
    Survivor,
    TransferClue,
}

impl IdentityLayer {
    pub(in crate::ui) fn label(self) -> &'static str {
        match self {
            Self::Account => "Account (EOS ID)",
            Self::Survivor => "Survivor (.arkprofile)",
            Self::TransferClue => "Transfer clue",
        }
    }
}

/// One entry in the unified chronological investigation timeline.
#[derive(Clone, Debug)]
pub(in crate::ui) struct TimelineEvent {
    pub(in crate::ui) timestamp: Option<DateTime<Local>>,
    pub(in crate::ui) time_text: String,
    pub(in crate::ui) layer: IdentityLayer,
    pub(in crate::ui) server_name: String,
    pub(in crate::ui) summary: String,
    pub(in crate::ui) detail: String,
}

/// Explicit prerequisite blockers before a single-player restore review should proceed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::ui) struct RecoveryBlocker {
    pub(in crate::ui) title: String,
    pub(in crate::ui) detail: String,
}

/// Summary of whether read-only investigation evidence is clean enough to proceed to restore review.
#[derive(Clone, Debug)]
pub(in crate::ui) struct RecoveryReadiness {
    pub(in crate::ui) blockers: Vec<RecoveryBlocker>,
}

impl RecoveryReadiness {
    pub(in crate::ui) fn is_blocked(&self) -> bool {
        !self.blockers.is_empty()
    }
}

/// Complete read-only investigation report returned by the local worker or connected host API.
#[derive(Clone, Debug)]
pub(in crate::ui) struct InvestigationReport {
    pub(in crate::ui) remote_host: Option<String>,
    pub(in crate::ui) eos_id: String,
    pub(in crate::ui) account_names: Vec<String>,
    pub(in crate::ui) survivor_names: Vec<String>,
    pub(in crate::ui) scanned_at: DateTime<Local>,
    pub(in crate::ui) cancelled: bool,
    pub(in crate::ui) timed_out: bool,
    pub(in crate::ui) profiles_checked: usize,
    pub(in crate::ui) save_roots_checked: usize,
    pub(in crate::ui) cluster_roots_checked: usize,
    pub(in crate::ui) backup_roots_checked: usize,
    pub(in crate::ui) archives_inspected: usize,
    pub(in crate::ui) unreadable_archives: usize,
    pub(in crate::ui) truncated: bool,
    pub(in crate::ui) tribe_files_seen: usize,
    pub(in crate::ui) live_profiles: Vec<LiveProfileFinding>,
    pub(in crate::ui) transfer_clues: Vec<TransferClue>,
    pub(in crate::ui) candidates: Vec<BackupCandidate>,
    pub(in crate::ui) uncertain_leads: Vec<UncertainLead>,
    pub(in crate::ui) timeline: Vec<TimelineEvent>,
    pub(in crate::ui) issues: Vec<SourceIssue>,
    pub(in crate::ui) readiness: RecoveryReadiness,
}

/// Progress update streamed from the worker thread.
pub(super) enum WorkerMessage {
    Progress { phase: String, done: usize, total: usize },
    Done(Box<InvestigationReport>),
}

/// Parses an optional incident timestamp entered as `YYYY-MM-DD HH:MM`.
pub(super) fn parse_incident_time(input: &str) -> Result<Option<NaiveDateTime>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M")
        .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S"))
        .map(Some)
        .map_err(|_| "Use YYYY-MM-DD HH:MM (for example 2026-11-24 14:30)".to_string())
}

/// Runs the complete read-only investigation. Safe to invoke on a worker thread or directly in tests.
pub(super) fn run_investigation(
    request: &InvestigationRequest,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(String, usize, usize),
) -> InvestigationReport {
    let eos_id = request.eos_id.trim().to_lowercase();
    let expected_profile_file = format!("{eos_id}.arkprofile");
    let expected_profile_bak = format!("{eos_id}.profilebak");

    let mut account_names = Vec::new();
    let mut survivor_names = Vec::new();
    for name in &request.known_names {
        push_unique_ci(&mut account_names, name);
    }

    let mut issues = Vec::new();
    let mut truncated = false;
    let mut timeline = Vec::new();

    // Collect sightings and path-difference notes from profile snapshots.
    for profile in &request.profiles {
        if cancel.load(Ordering::Relaxed) {
            truncated = true;
            break;
        }
        let problem = if let Some(why) = &profile.run_resolution_error {
            Some((SourceIssueKind::UnverifiedRun, why.clone()))
        } else if let Some(detail) = backup::investigation::coverage_problem(
            &profile.install,
            profile.active_saves.as_deref(),
            profile.active_cluster_dir.as_deref(),
        ) {
            Some((SourceIssueKind::Unreadable, detail.to_owned()))
        } else if profile.invalid_cluster_id || (!profile.cluster_id.trim().is_empty() && profile.active_cluster_dir.is_none()) {
            Some((
                SourceIssueKind::Unreadable,
                "Could not identify the active cluster transfer folder. Check the cluster ID and directory options.".to_owned(),
            ))
        } else {
            None
        };
        if let Some((kind, detail)) = problem {
            truncated = true;
            push_issue(
                &mut issues,
                &mut truncated,
                SourceIssue {
                    scope: profile.name.clone(),
                    path: None,
                    kind,
                    detail,
                },
            );
        }
        if profile.online_now {
            push_unique_ci(&mut account_names, &profile.online_account);
            push_unique_ci(&mut survivor_names, &profile.online_survivor);
            timeline.push(TimelineEvent {
                timestamp: Some(request.requested_at),
                time_text: when_text(Some(request.requested_at)),
                layer: IdentityLayer::Account,
                server_name: profile.name.clone(),
                summary: if profile.roster_uncertain {
                    "Listed in an incomplete or stale roster. Current status unconfirmed.".into()
                } else {
                    "Currently online".into()
                },
                detail: format!(
                    "Map: {}, survivor: {}",
                    map_name(&profile.map),
                    if profile.online_survivor.trim().is_empty() {
                        "unknown"
                    } else {
                        profile.online_survivor.trim()
                    }
                ),
            });
        }
        if let Some(history) = &profile.history_entry {
            push_unique_ci(&mut account_names, &history.name);
            push_unique_ci(&mut survivor_names, &history.profile);
            let last_dt = parse_seen_local(&history.last_seen);
            timeline.push(TimelineEvent {
                timestamp: last_dt,
                time_text: last_dt.map_or_else(|| history.last_seen.clone(), |dt| when_text(Some(dt))),
                layer: IdentityLayer::Account,
                server_name: profile.name.clone(),
                summary: format!("Last seen in history ({})", plural(history.sessions as usize, "session")),
                detail: format!(
                    "Map: {}, account: {}, survivor: {}",
                    map_name(&profile.map),
                    non_empty_or(&history.name, "unknown"),
                    non_empty_or(&history.profile, "unknown")
                ),
            });
        }
    }

    // Deduplicate physical save, cluster and backup roots while preserving all owning profiles.
    let save_groups = deduplicate_roots(
        request
            .profiles
            .iter()
            .filter_map(|p| p.active_saves.as_ref().map(|path| (path.clone(), p))),
    );
    let cluster_groups = deduplicate_roots(
        request
            .profiles
            .iter()
            .filter_map(|p| p.active_cluster_dir.as_ref().map(|path| (path.clone(), p))),
    );
    let backup_groups = deduplicate_roots(
        request
            .profiles
            .iter()
            .filter_map(|p| p.active_backups.as_ref().map(|path| (path.clone(), p))),
    );

    let total_steps = save_groups.len() + cluster_groups.len() + backup_groups.len();
    let mut done_steps = 0usize;

    let mut live_profiles = Vec::new();
    let mut transfer_clues = Vec::new();
    let mut candidates = Vec::new();
    let mut uncertain_leads = Vec::new();
    let mut archives_inspected = 0usize;
    let mut unreadable_archives = 0usize;
    let mut tribe_files_seen = 0usize;

    // 1. Inspect deduplicated live save roots (read-only, no symlink traversal).
    for group in &save_groups {
        if cancel.load(Ordering::Relaxed) {
            return finalize_report(
                request,
                &eos_id,
                account_names,
                survivor_names,
                true,
                save_groups.len(),
                cluster_groups.len(),
                backup_groups.len(),
                archives_inspected,
                unreadable_archives,
                truncated,
                tribe_files_seen,
                live_profiles,
                transfer_clues,
                candidates,
                uncertain_leads,
                timeline,
                issues,
            );
        }
        on_progress(format!("Checking live saves ({})", group.label()), done_steps, total_steps);
        scan_save_root(
            group,
            &expected_profile_file,
            &expected_profile_bak,
            cancel,
            &mut live_profiles,
            &mut tribe_files_seen,
            &mut truncated,
            &mut issues,
        );
        done_steps += 1;
    }

    // 2. Inspect deduplicated cluster transfer folders (read-only clues).
    for group in &cluster_groups {
        if cancel.load(Ordering::Relaxed) {
            return finalize_report(
                request,
                &eos_id,
                account_names,
                survivor_names,
                true,
                save_groups.len(),
                cluster_groups.len(),
                backup_groups.len(),
                archives_inspected,
                unreadable_archives,
                truncated,
                tribe_files_seen,
                live_profiles,
                transfer_clues,
                candidates,
                uncertain_leads,
                timeline,
                issues,
            );
        }
        on_progress(format!("Checking cluster folder ({})", group.label()), done_steps, total_steps);
        scan_cluster_root(group, &eos_id, cancel, &mut transfer_clues, &mut truncated, &mut issues);
        done_steps += 1;
    }

    // 3. Inspect deduplicated backup roots (per-player zips + world zips).
    let target_cluster = request
        .source_endpoint
        .as_deref()
        .or(request.destination_endpoint.as_deref())
        .and_then(|ep| request.profiles.iter().find(|p| p.endpoint == ep))
        .map(|p| p.cluster_id.as_str())
        .filter(|c| !c.trim().is_empty());

    for group in &backup_groups {
        if cancel.load(Ordering::Relaxed) {
            return finalize_report(
                request,
                &eos_id,
                account_names,
                survivor_names,
                true,
                save_groups.len(),
                cluster_groups.len(),
                backup_groups.len(),
                archives_inspected,
                unreadable_archives,
                truncated,
                tribe_files_seen,
                live_profiles,
                transfer_clues,
                candidates,
                uncertain_leads,
                timeline,
                issues,
            );
        }
        on_progress(format!("Searching backups ({})", group.label()), done_steps, total_steps);
        scan_backup_root(
            group,
            &request.backup_claims,
            &eos_id,
            &expected_profile_file,
            &expected_profile_bak,
            request.source_endpoint.as_deref(),
            request.destination_endpoint.as_deref(),
            target_cluster,
            cancel,
            &mut candidates,
            &mut uncertain_leads,
            &mut archives_inspected,
            &mut unreadable_archives,
            &mut tribe_files_seen,
            &mut truncated,
            &mut issues,
        );
        done_steps += 1;
    }

    on_progress("Ranking candidates".into(), total_steps, total_steps);

    finalize_report(
        request,
        &eos_id,
        account_names,
        survivor_names,
        cancel.load(Ordering::Relaxed),
        save_groups.len(),
        cluster_groups.len(),
        backup_groups.len(),
        archives_inspected,
        unreadable_archives,
        truncated,
        tribe_files_seen,
        live_profiles,
        transfer_clues,
        candidates,
        uncertain_leads,
        timeline,
        issues,
    )
}

#[allow(clippy::too_many_arguments)]
fn finalize_report(
    request: &InvestigationRequest,
    eos_id: &str,
    account_names: Vec<String>,
    survivor_names: Vec<String>,
    cancelled: bool,
    save_roots_checked: usize,
    cluster_roots_checked: usize,
    backup_roots_checked: usize,
    archives_inspected: usize,
    unreadable_archives: usize,
    truncated: bool,
    tribe_files_seen: usize,
    mut live_profiles: Vec<LiveProfileFinding>,
    transfer_clues: Vec<TransferClue>,
    mut candidates: Vec<BackupCandidate>,
    uncertain_leads: Vec<UncertainLead>,
    mut timeline: Vec<TimelineEvent>,
    issues: Vec<SourceIssue>,
) -> InvestigationReport {
    live_profiles.sort_by(|a, b| a.path.cmp(&b.path));
    rank_candidates(
        &mut candidates,
        request.source_endpoint.as_deref(),
        request.destination_endpoint.as_deref(),
        request.incident_time,
        request.requested_at,
    );

    for live in &live_profiles {
        let kind_label = match live.kind {
            LiveProfileKind::ActiveArkProfile => "Current survivor profile on disk",
            LiveProfileKind::GameBackupProfileBak => "Game .profilebak copy on disk",
        };
        timeline.push(TimelineEvent {
            timestamp: live.modified,
            time_text: when_text(live.modified),
            layer: IdentityLayer::Survivor,
            server_name: live.server_names.join(", "),
            summary: format!("{kind_label} ({})", format_size(live.size)),
            detail: format!("Map: {}, file: {}", map_name(&live.map), live.path.display()),
        });
    }

    for clue in &transfer_clues {
        timeline.push(TimelineEvent {
            timestamp: clue.modified,
            time_text: when_text(clue.modified),
            layer: IdentityLayer::TransferClue,
            server_name: clue.server_names.join(", "),
            summary: format!("Cluster transfer file clue: {} ({})", clue.file_name, format_size(clue.size)),
            detail: format!("Cluster {}, folder: {}", clue.cluster_id, clue.folder.display()),
        });
    }

    for candidate in candidates.iter().take(20) {
        timeline.push(TimelineEvent {
            timestamp: candidate.timestamp,
            time_text: when_text(candidate.timestamp),
            layer: IdentityLayer::Survivor,
            server_name: candidate.server_name.clone(),
            summary: format!("{} ({})", candidate.source.label(), format_size(candidate.entry_size)),
            detail: format!(
                "{}, {}",
                candidate
                    .archive_path
                    .file_name()
                    .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
                candidate.selection_reason
            ),
        });
    }

    timeline.sort_by_key(|event| std::cmp::Reverse(event.timestamp));

    let mut report = InvestigationReport {
        remote_host: None,
        eos_id: eos_id.to_string(),
        account_names,
        survivor_names,
        scanned_at: Local::now(),
        cancelled,
        timed_out: false,
        profiles_checked: request.profiles.len(),
        save_roots_checked,
        cluster_roots_checked,
        backup_roots_checked,
        archives_inspected,
        unreadable_archives,
        truncated,
        tribe_files_seen,
        live_profiles,
        transfer_clues,
        candidates,
        uncertain_leads,
        timeline,
        issues,
        readiness: RecoveryReadiness { blockers: Vec::new() },
    };
    report.readiness = assess_readiness(&report, request);
    report
}

struct DeduplicatedRoot<'a> {
    path: PathBuf,
    profiles: Vec<&'a ProfileTarget>,
}

impl DeduplicatedRoot<'_> {
    fn label(&self) -> String {
        self.profiles.iter().map(|p| p.name.as_str()).collect::<Vec<_>>().join(", ")
    }
}

fn deduplicate_roots<'a>(items: impl IntoIterator<Item = (PathBuf, &'a ProfileTarget)>) -> Vec<DeduplicatedRoot<'a>> {
    let mut groups: Vec<DeduplicatedRoot<'a>> = Vec::new();
    for (path, profile) in items {
        if let Some(existing) = groups.iter_mut().find(|g| same_folder(&g.path, &path)) {
            if !existing.profiles.iter().any(|p| p.endpoint == profile.endpoint) {
                existing.profiles.push(profile);
            }
        } else {
            groups.push(DeduplicatedRoot {
                path,
                profiles: vec![profile],
            });
        }
    }
    groups
}

/// Validates that `dir` (and `base`, plus every existing component between them) is reachable,
/// a real directory, and not a reparse point / symlink.
fn check_readable_dir(
    scope: &str,
    dir: &Path,
    base: Option<&Path>,
    issues: &mut Vec<SourceIssue>,
    truncated: &mut bool,
) -> Option<fs::ReadDir> {
    match open_scan_dir(dir, base) {
        ScanDir::Readable(entries) => Some(*entries),
        ScanDir::Absent => None,
        ScanDir::Unreachable => {
            *truncated = true;
            push_issue(
                issues,
                truncated,
                SourceIssue {
                    scope: scope.to_string(),
                    path: Some(dir.to_path_buf()),
                    kind: SourceIssueKind::Unreachable,
                    detail: "Folder is offline or unreachable".into(),
                },
            );
            None
        }
        ScanDir::Symlink => {
            *truncated = true;
            push_issue(
                issues,
                truncated,
                SourceIssue {
                    scope: scope.to_string(),
                    path: Some(dir.to_path_buf()),
                    kind: SourceIssueKind::SymlinkSkipped,
                    detail: "Skipped symbolic link or junction without following it".into(),
                },
            );
            None
        }
        ScanDir::Unreadable(err) => {
            *truncated = true;
            let detail = match err.kind() {
                io::ErrorKind::NotADirectory => "Expected a folder, found another type of file".into(),
                _ => format!("Could not inspect or list folder: {err}"),
            };
            push_issue(
                issues,
                truncated,
                SourceIssue {
                    scope: scope.to_string(),
                    path: Some(dir.to_path_buf()),
                    kind: SourceIssueKind::Unreadable,
                    detail,
                },
            );
            None
        }
    }
}

fn report_listing<T>(
    scope: &str,
    dir: &Path,
    listing: &backup::investigation::Listing<T>,
    issues: &mut Vec<SourceIssue>,
    truncated: &mut bool,
) {
    for (present, kind, detail) in [
        (
            listing.symlink,
            SourceIssueKind::SymlinkSkipped,
            "Skipped a linked archive without following it",
        ),
        (
            listing.unreadable,
            SourceIssueKind::Unreadable,
            "A backup entry was unreadable, empty or not a regular file",
        ),
        (
            listing.truncated,
            SourceIssueKind::Truncated,
            "Backup directory or archive count limit reached",
        ),
    ] {
        if present {
            *truncated = true;
            push_issue(
                issues,
                truncated,
                SourceIssue {
                    scope: scope.to_string(),
                    path: Some(dir.to_path_buf()),
                    kind,
                    detail: detail.into(),
                },
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_save_root(
    group: &DeduplicatedRoot<'_>,
    expected_profile_file: &str,
    expected_profile_bak: &str,
    cancel: &AtomicBool,
    live_profiles: &mut Vec<LiveProfileFinding>,
    tribe_files_seen: &mut usize,
    truncated: &mut bool,
    issues: &mut Vec<SourceIssue>,
) {
    let scope = group.label();
    if cancel.load(Ordering::Relaxed) {
        *truncated = true;
        return;
    }
    let base = group
        .profiles
        .first()
        .map(|p| p.install.as_path())
        .filter(|p| !p.as_os_str().is_empty());
    let entries = check_readable_dir(&scope, &group.path, base, issues, truncated);
    for profile in group.profiles.iter().skip(1) {
        if let Some(other_path) = profile.active_saves.as_deref() {
            let other_base = (!profile.install.as_os_str().is_empty()).then_some(profile.install.as_path());
            if other_path != group.path.as_path() || other_base != base {
                let _ = check_readable_dir(&profile.name, other_path, other_base, issues, truncated);
            }
        }
    }
    let Some(entries) = entries else {
        return;
    };

    let any_running = group.profiles.iter().any(|p| p.is_running_or_transitional());
    let mut save_in_progress = false;
    let mut matched = Vec::new();
    let mut seen = 0usize;

    for entry in entries {
        if cancel.load(Ordering::Relaxed) {
            *truncated = true;
            return;
        }
        seen += 1;
        if seen > MAX_DIR_ENTRIES {
            *truncated = true;
            push_issue(
                issues,
                truncated,
                SourceIssue {
                    scope: scope.clone(),
                    path: Some(group.path.clone()),
                    kind: SourceIssueKind::Truncated,
                    detail: format!("Stopped listing after {} entries", MAX_DIR_ENTRIES),
                },
            );
            break;
        }
        let Ok(entry) = entry else {
            *truncated = true;
            push_issue(
                issues,
                truncated,
                SourceIssue {
                    scope: scope.clone(),
                    path: Some(group.path.clone()),
                    kind: SourceIssueKind::Unreadable,
                    detail: "One or more entries in the save folder could not be read".into(),
                },
            );
            continue;
        };
        let file_name = entry.file_name().to_string_lossy().into_owned();
        let lower = file_name.to_lowercase();
        if lower.ends_with(".ark-journal") || lower.ends_with(".ark-wal") {
            save_in_progress = true;
            continue;
        }
        if lower.ends_with(".arktribe") || lower.ends_with(".arktributetribe") {
            *tribe_files_seen += 1;
            continue;
        }
        let kind = if lower == expected_profile_file {
            LiveProfileKind::ActiveArkProfile
        } else if lower == expected_profile_bak {
            LiveProfileKind::GameBackupProfileBak
        } else {
            continue;
        };
        if matched.len() + live_profiles.len() >= MAX_CANDIDATES {
            *truncated = true;
            break;
        }
        let path = entry.path();
        match fs::symlink_metadata(&path) {
            Ok(meta) if is_reparse(&meta) => {
                *truncated = true;
                push_issue(
                    issues,
                    truncated,
                    SourceIssue {
                        scope: scope.clone(),
                        path: Some(path),
                        kind: SourceIssueKind::SymlinkSkipped,
                        detail: "Skipped symlinked profile file without following it".into(),
                    },
                );
            }
            Ok(meta) if meta.is_file() => {
                matched.push((path, kind, meta.len(), meta.modified().ok().map(DateTime::<Local>::from)));
            }
            Ok(_) => {
                *truncated = true;
                push_issue(
                    issues,
                    truncated,
                    SourceIssue {
                        scope: scope.clone(),
                        path: Some(path),
                        kind: SourceIssueKind::Unreadable,
                        detail: "Expected a regular player or transfer file".into(),
                    },
                );
            }
            Err(err) => {
                *truncated = true;
                push_issue(
                    issues,
                    truncated,
                    SourceIssue {
                        scope: scope.clone(),
                        path: Some(path),
                        kind: SourceIssueKind::Unreadable,
                        detail: format!("Could not read profile metadata: {err}"),
                    },
                );
            }
        }
    }

    if any_running || save_in_progress {
        push_issue(
            issues,
            truncated,
            SourceIssue {
                scope: scope.clone(),
                path: Some(group.path.clone()),
                kind: if save_in_progress {
                    SourceIssueKind::SaveJournal
                } else {
                    SourceIssueKind::RunningOrLocked
                },
                detail: if save_in_progress {
                    "A save journal is present; live profile files may be changing".into()
                } else {
                    "Server is running; live profile files may be held open or changing".into()
                },
            },
        );
    }

    let endpoints: Vec<String> = group.profiles.iter().map(|p| p.endpoint.clone()).collect();
    let server_names: Vec<String> = group.profiles.iter().map(|p| p.name.clone()).collect();
    let map = group.profiles.first().map(|p| p.map.clone()).unwrap_or_default();
    let configured_differs = group
        .profiles
        .iter()
        .find(|p| p.saves_path_differs())
        .and_then(|p| p.configured_saves.clone());

    for (path, kind, size, modified) in matched {
        live_profiles.push(LiveProfileFinding {
            local_revision: if any_running || save_in_progress {
                None
            } else {
                fs::File::open(&path).and_then(|file| backup::ArchiveStamp::read(&file)).ok()
            },
            endpoints: endpoints.clone(),
            server_names: server_names.clone(),
            map: map.clone(),
            path,
            configured_differs: configured_differs.clone(),
            path_differs_note: None,
            kind,
            size,
            modified,
            server_running: any_running,
            save_in_progress,
        });
    }
}

fn scan_cluster_root(
    group: &DeduplicatedRoot<'_>,
    eos_id: &str,
    cancel: &AtomicBool,
    transfer_clues: &mut Vec<TransferClue>,
    truncated: &mut bool,
    issues: &mut Vec<SourceIssue>,
) {
    let scope = format!("Cluster ({})", group.label());
    if cancel.load(Ordering::Relaxed) {
        *truncated = true;
        return;
    }
    let base = group.path.ancestors().nth(2);
    let entries = check_readable_dir(&scope, &group.path, base, issues, truncated);
    for profile in group.profiles.iter().skip(1) {
        if let Some(other_path) = profile.active_cluster_dir.as_deref() {
            if other_path != group.path.as_path() {
                let _ = check_readable_dir(&scope, other_path, other_path.ancestors().nth(2), issues, truncated);
            }
        }
    }
    let Some(entries) = entries else {
        return;
    };
    let any_running = group.profiles.iter().any(|p| p.is_running_or_transitional());
    let cluster_id = group.profiles.first().map(|p| p.cluster_id.clone()).unwrap_or_default();
    let configured_differs = group
        .profiles
        .iter()
        .find(|p| p.cluster_path_differs())
        .and_then(|p| p.configured_cluster_dir.clone());
    let server_names: Vec<String> = group.profiles.iter().map(|p| p.name.clone()).collect();
    let mut seen = 0usize;

    for entry in entries {
        if cancel.load(Ordering::Relaxed) {
            *truncated = true;
            return;
        }
        seen += 1;
        if seen > MAX_DIR_ENTRIES {
            *truncated = true;
            push_issue(
                issues,
                truncated,
                SourceIssue {
                    scope: scope.clone(),
                    path: Some(group.path.clone()),
                    kind: SourceIssueKind::Truncated,
                    detail: format!("Stopped listing cluster folder after {} entries", MAX_DIR_ENTRIES),
                },
            );
            break;
        }
        let Ok(entry) = entry else {
            *truncated = true;
            push_issue(
                issues,
                truncated,
                SourceIssue {
                    scope: scope.clone(),
                    path: Some(group.path.clone()),
                    kind: SourceIssueKind::Unreadable,
                    detail: "One or more entries in the cluster folder could not be read".into(),
                },
            );
            continue;
        };
        let file_name = entry.file_name().to_string_lossy().into_owned();
        let lower = file_name.to_lowercase();
        let stem = lower.split('.').next().unwrap_or("");
        if lower != eos_id && stem != eos_id {
            continue;
        }
        if transfer_clues.len() >= MAX_LEADS {
            *truncated = true;
            break;
        }
        let path = entry.path();
        match fs::symlink_metadata(&path) {
            Ok(meta) if is_reparse(&meta) => {
                *truncated = true;
                push_issue(
                    issues,
                    truncated,
                    SourceIssue {
                        scope: scope.clone(),
                        path: Some(path),
                        kind: SourceIssueKind::SymlinkSkipped,
                        detail: "Skipped symlinked transfer file without following it".into(),
                    },
                );
            }
            Ok(meta) if meta.is_file() => {
                transfer_clues.push(TransferClue {
                    cluster_id: cluster_id.clone(),
                    server_names: server_names.clone(),
                    folder: group.path.clone(),
                    configured_differs: configured_differs.clone(),
                    path_differs_note: None,
                    file_name,
                    size: meta.len(),
                    modified: meta.modified().ok().map(DateTime::<Local>::from),
                    any_server_running: any_running,
                });
            }
            Ok(_) => {
                *truncated = true;
                push_issue(
                    issues,
                    truncated,
                    SourceIssue {
                        scope: scope.clone(),
                        path: Some(path),
                        kind: SourceIssueKind::Unreadable,
                        detail: "Expected a regular player or transfer file".into(),
                    },
                );
            }
            Err(err) => {
                *truncated = true;
                push_issue(
                    issues,
                    truncated,
                    SourceIssue {
                        scope: scope.clone(),
                        path: Some(path),
                        kind: SourceIssueKind::Unreadable,
                        detail: format!("Could not read transfer file metadata: {err}"),
                    },
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_backup_root(
    group: &DeduplicatedRoot<'_>,
    claims: &backup::investigation::BackupClaims,
    eos_id: &str,
    expected_profile_file: &str,
    expected_profile_bak: &str,
    source_endpoint: Option<&str>,
    destination_endpoint: Option<&str>,
    target_cluster: Option<&str>,
    cancel: &AtomicBool,
    candidates: &mut Vec<BackupCandidate>,
    uncertain_leads: &mut Vec<UncertainLead>,
    archives_inspected: &mut usize,
    unreadable_archives: &mut usize,
    tribe_files_seen: &mut usize,
    truncated: &mut bool,
    issues: &mut Vec<SourceIssue>,
) {
    let scope = format!("Backups ({})", group.label());
    for profile in &group.profiles {
        if profile.backups_path_differs() {
            if let Some(cfg_path) = &profile.configured_backups {
                push_issue(
                    issues,
                    truncated,
                    SourceIssue {
                        scope: profile.name.clone(),
                        path: Some(cfg_path.clone()),
                        kind: SourceIssueKind::RunningOrLocked,
                        detail: format!(
                            "Active backup folder ({}) differs from configured backup folder",
                            group.path.display()
                        ),
                    },
                );
            }
        }
    }
    if cancel.load(Ordering::Relaxed) {
        *truncated = true;
        return;
    }
    let base = group.profiles.first().and_then(|p| p.backup_base.as_deref());
    let world_entries = check_readable_dir(&scope, &group.path, base, issues, truncated);
    for profile in group.profiles.iter().skip(1) {
        if let Some(other_path) = profile.active_backups.as_deref() {
            let other_base = profile.backup_base.as_deref();
            if other_path != group.path.as_path() || other_base != base {
                let _ = check_readable_dir(&scope, other_path, other_base, issues, truncated);
            }
        }
    }
    let Some(world_entries) = world_entries else {
        return;
    };

    let primary_profile = group.profiles[0];
    let relevance_for = |profile: &ProfileTarget| -> MapRelevance {
        if source_endpoint == Some(profile.endpoint.as_str()) {
            MapRelevance::ExpectedSource
        } else if destination_endpoint == Some(profile.endpoint.as_str()) {
            MapRelevance::ExpectedDestination
        } else if target_cluster.is_some_and(|c| !c.is_empty() && profile.cluster_id == c) {
            MapRelevance::SameCluster
        } else {
            MapRelevance::OtherMap
        }
    };

    // A. Inspect per-player profile backups (`PlayerProfile/*.zip`).
    let player_dir = group.path.join(PLAYER_FOLDER);
    if cancel.load(Ordering::Relaxed) {
        *truncated = true;
        return;
    }
    if let Some(entries) = check_readable_dir(&scope, &player_dir, Some(&group.path), issues, truncated) {
        let unambiguous = group.profiles.len() == 1 && claims.unique_owner(&group.path);
        let listing = backup::investigation::newest(
            entries,
            MAX_DIR_ENTRIES,
            MAX_PLAYER_ARCHIVES_PER_ROOT,
            || cancel.load(Ordering::Relaxed),
            |path| {
                backup::parse_player_zip(path)
                    .filter(|pb| pb.id.eq_ignore_ascii_case(eos_id))
                    .map(|pb| pb.at)
            },
        );
        report_listing(&scope, &player_dir, &listing, issues, truncated);
        if listing.stopped {
            *truncated = true;
            return;
        }
        for ((_, path), archive_size) in listing.files.into_iter().rev() {
            let Some(pb) = backup::parse_player_zip(&path) else {
                *truncated = true;
                continue;
            };
            if cancel.load(Ordering::Relaxed) {
                *truncated = true;
                return;
            }
            if candidates.len() >= MAX_CANDIDATES {
                *truncated = true;
                push_issue(
                    issues,
                    truncated,
                    SourceIssue {
                        scope: scope.clone(),
                        path: Some(player_dir.clone()),
                        kind: SourceIssueKind::Truncated,
                        detail: "Reached the investigation candidate limit".into(),
                    },
                );
                break;
            }
            if fs::symlink_metadata(&pb.path).is_ok_and(|m| is_reparse(&m)) {
                *truncated = true;
                push_issue(
                    issues,
                    truncated,
                    SourceIssue {
                        scope: scope.clone(),
                        path: Some(pb.path),
                        kind: SourceIssueKind::SymlinkSkipped,
                        detail: "Skipped symlinked player backup archive".into(),
                    },
                );
                continue;
            }
            *archives_inspected += 1;
            match inspect_zip_profile(&pb.path, expected_profile_file, expected_profile_bak, eos_id, cancel) {
                Ok(inspected) => {
                    *truncated |= inspected.truncated || inspected.cancelled;
                    if inspected.cancelled {
                        return;
                    }
                    if inspected.archive_unreadable {
                        *unreadable_archives += 1;
                        *truncated = true;
                        let detail = inspected
                            .archive_issue
                            .as_deref()
                            .unwrap_or("Player backup archive failed integrity verification");
                        push_issue(
                            issues,
                            truncated,
                            SourceIssue {
                                scope: scope.clone(),
                                path: Some(pb.path.clone()),
                                kind: SourceIssueKind::Unreadable,
                                detail: detail.to_string(),
                            },
                        );
                    }
                    match inspected.profile {
                        ExactProfileStatus::Verified {
                            name: entry_name,
                            size: entry_size,
                            crc32,
                        } => {
                            let owner_ok = inspected.owner.as_deref().is_none_or(|o| o == primary_profile.endpoint);
                            if group.profiles.len() == 1 && owner_ok && (inspected.owner.is_some() || unambiguous) {
                                candidates.push(BackupCandidate {
                                    endpoint: primary_profile.endpoint.clone(),
                                    server_name: primary_profile.name.clone(),
                                    map: primary_profile.map.clone(),
                                    cluster_id: primary_profile.cluster_id.clone(),
                                    source: CandidateSource::PlayerBackup,
                                    archive_path: pb.path.clone(),
                                    entry_name,
                                    entry_size,
                                    archive_size,
                                    archive_stamp: None,
                                    recovery_revision: None,
                                    profile_crc32: Some(format!("{crc32:08x}")),
                                    timestamp: pb.at,
                                    manual: false,
                                    relevance: relevance_for(primary_profile),
                                    selection_reason: String::new(),
                                    elapsed_text: String::new(),
                                    progress_note: String::new(),
                                });
                            } else {
                                push_lead(
                                    uncertain_leads,
                                    truncated,
                                    UncertainLead {
                                        server_name: group.label(),
                                        map: primary_profile.map.clone(),
                                        archive_path: pb.path.clone(),
                                        entry_name,
                                        timestamp: pb.at,
                                        reason: if !owner_ok {
                                            "Player backup owner metadata belongs to a different profile".into()
                                        } else {
                                            "Player backup ownership is uncertain. Confirm the source map before restoring.".into()
                                        },
                                    },
                                );
                            }
                        }
                        ExactProfileStatus::Unverified { entry_name, reason } => {
                            push_lead(
                                uncertain_leads,
                                truncated,
                                UncertainLead {
                                    server_name: group.label(),
                                    map: primary_profile.map.clone(),
                                    archive_path: pb.path.clone(),
                                    entry_name,
                                    timestamp: pb.at,
                                    reason,
                                },
                            );
                        }
                        ExactProfileStatus::Missing => {
                            push_lead(
                                uncertain_leads,
                                truncated,
                                UncertainLead {
                                    server_name: group.label(),
                                    map: primary_profile.map.clone(),
                                    archive_path: pb.path.clone(),
                                    entry_name: expected_profile_file.to_string(),
                                    timestamp: pb.at,
                                    reason: "Player backup filename matches EOS ID, but archive lacks the exact .arkprofile entry".into(),
                                },
                            );
                        }
                    }
                    for (entry_name, note) in inspected.other_leads {
                        push_lead(
                            uncertain_leads,
                            truncated,
                            UncertainLead {
                                server_name: group.label(),
                                map: primary_profile.map.clone(),
                                archive_path: pb.path.clone(),
                                entry_name,
                                timestamp: pb.at,
                                reason: note,
                            },
                        );
                    }
                }
                Err(why) => {
                    *unreadable_archives += 1;
                    *truncated = true;
                    let (kind, detail) = if why.kind() == io::ErrorKind::WouldBlock {
                        (
                            SourceIssueKind::RunningOrLocked,
                            "Another backup scan is using this volume; retry after it finishes".to_string(),
                        )
                    } else {
                        (
                            SourceIssueKind::Unreadable,
                            format!("Player backup archive could not be verified: {why}"),
                        )
                    };
                    push_issue(
                        issues,
                        truncated,
                        SourceIssue {
                            scope: scope.clone(),
                            path: Some(pb.path),
                            kind,
                            detail,
                        },
                    );
                }
            }
        }
    }

    // B. Inspect world backups (`<backups_dir>/*.zip`).
    let listing = backup::investigation::newest(
        world_entries,
        MAX_DIR_ENTRIES,
        MAX_WORLD_ARCHIVES_PER_ROOT,
        || cancel.load(Ordering::Relaxed),
        backup::stamp_of,
    );
    report_listing(&scope, &group.path, &listing, issues, truncated);
    if listing.stopped {
        *truncated = true;
        return;
    }
    for ((when, archive_path), archive_size) in listing.files.into_iter().rev() {
        if cancel.load(Ordering::Relaxed) {
            *truncated = true;
            return;
        }
        if candidates.len() >= MAX_CANDIDATES {
            *truncated = true;
            push_issue(
                issues,
                truncated,
                SourceIssue {
                    scope: scope.clone(),
                    path: Some(group.path.clone()),
                    kind: SourceIssueKind::Truncated,
                    detail: "Reached the investigation candidate limit".into(),
                },
            );
            break;
        }
        if fs::symlink_metadata(&archive_path).is_ok_and(|m| is_reparse(&m)) {
            *truncated = true;
            push_issue(
                issues,
                truncated,
                SourceIssue {
                    scope: scope.clone(),
                    path: Some(archive_path),
                    kind: SourceIssueKind::SymlinkSkipped,
                    detail: "Skipped symlinked world backup archive".into(),
                },
            );
            continue;
        }
        *archives_inspected += 1;
        let inspected = match inspect_zip_profile(&archive_path, expected_profile_file, expected_profile_bak, eos_id, cancel) {
            Ok(inspected) => inspected,
            Err(why) => {
                *unreadable_archives += 1;
                *truncated = true;
                let (kind, detail) = if why.kind() == io::ErrorKind::WouldBlock {
                    (
                        SourceIssueKind::RunningOrLocked,
                        "Another backup scan is using this volume; retry after it finishes".to_string(),
                    )
                } else {
                    (
                        SourceIssueKind::Unreadable,
                        format!("World backup archive could not be verified: {why}"),
                    )
                };
                push_issue(
                    issues,
                    truncated,
                    SourceIssue {
                        scope: scope.clone(),
                        path: Some(archive_path),
                        kind,
                        detail,
                    },
                );
                continue;
            }
        };
        *truncated |= inspected.truncated || inspected.cancelled;
        if inspected.cancelled {
            return;
        }
        *tribe_files_seen += inspected.tribe_entries;
        if inspected.archive_unreadable {
            *unreadable_archives += 1;
            *truncated = true;
            let detail = inspected
                .archive_issue
                .as_deref()
                .unwrap_or("World backup archive failed integrity verification");
            push_issue(
                issues,
                truncated,
                SourceIssue {
                    scope: scope.clone(),
                    path: Some(archive_path.clone()),
                    kind: SourceIssueKind::Unreadable,
                    detail: detail.to_string(),
                },
            );
        }

        let archive_name = archive_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let owner_profile = inspected
            .owner
            .as_deref()
            .and_then(|owner| group.profiles.iter().copied().find(|p| p.endpoint == owner));
        let owner_matches = owner_profile.is_some();
        let matched_profile = owner_profile.unwrap_or(primary_profile);
        let map_matches = backup::own_file(&archive_name, &matched_profile.map).is_some();
        let incomplete = backup::is_incomplete(&archive_path, &matched_profile.map);
        let manual = backup::is_manual(&archive_path);

        match inspected.profile {
            ExactProfileStatus::Verified {
                name: entry_name,
                size: entry_size,
                crc32,
            } => {
                let verified = owner_matches && map_matches && !incomplete;
                if verified {
                    candidates.push(BackupCandidate {
                        endpoint: matched_profile.endpoint.clone(),
                        server_name: matched_profile.name.clone(),
                        map: matched_profile.map.clone(),
                        cluster_id: matched_profile.cluster_id.clone(),
                        source: CandidateSource::WorldBackup,
                        archive_path: archive_path.clone(),
                        entry_name,
                        entry_size,
                        archive_size,
                        archive_stamp: inspected.stamp,
                        recovery_revision: None,
                        profile_crc32: Some(format!("{crc32:08x}")),
                        timestamp: Some(when),
                        manual,
                        relevance: relevance_for(matched_profile),
                        selection_reason: String::new(),
                        elapsed_text: String::new(),
                        progress_note: String::new(),
                    });
                } else {
                    let mut reasons = Vec::new();
                    if !owner_matches {
                        match &inspected.owner {
                            Some(other) => reasons.push(format!("archive owner is '{other}', not this profile")),
                            None => reasons.push("archive has no recorded owner metadata".to_string()),
                        }
                    }
                    if !map_matches {
                        reasons.push(format!("archive filename does not match map {}", matched_profile.map));
                    }
                    if incomplete {
                        reasons.push("world backup is marked incomplete".to_string());
                    }
                    push_lead(
                        uncertain_leads,
                        truncated,
                        UncertainLead {
                            server_name: matched_profile.name.clone(),
                            map: matched_profile.map.clone(),
                            archive_path: archive_path.clone(),
                            entry_name,
                            timestamp: Some(when),
                            reason: reasons.join("; "),
                        },
                    );
                }
            }
            ExactProfileStatus::Unverified { entry_name, reason } => {
                push_lead(
                    uncertain_leads,
                    truncated,
                    UncertainLead {
                        server_name: matched_profile.name.clone(),
                        map: matched_profile.map.clone(),
                        archive_path: archive_path.clone(),
                        entry_name,
                        timestamp: Some(when),
                        reason,
                    },
                );
            }
            ExactProfileStatus::Missing => {}
        }

        for (entry_name, note) in inspected.other_leads {
            push_lead(
                uncertain_leads,
                truncated,
                UncertainLead {
                    server_name: matched_profile.name.clone(),
                    map: matched_profile.map.clone(),
                    archive_path: archive_path.clone(),
                    entry_name,
                    timestamp: Some(when),
                    reason: note,
                },
            );
        }
    }
}

fn push_issue(issues: &mut Vec<SourceIssue>, truncated: &mut bool, issue: SourceIssue) {
    if issues.len() < MAX_ISSUES {
        issues.push(issue);
    } else {
        *truncated = true;
    }
}

fn push_lead(leads: &mut Vec<UncertainLead>, truncated: &mut bool, lead: UncertainLead) {
    if leads.len() < MAX_LEADS {
        leads.push(lead);
    } else {
        *truncated = true;
    }
}

enum ExactProfileStatus {
    Verified { name: String, size: u64, crc32: u32 },
    Unverified { entry_name: String, reason: String },
    Missing,
}

struct ZipInspection {
    stamp: Option<backup::ArchiveStamp>,
    owner: Option<String>,
    profile: ExactProfileStatus,
    other_leads: Vec<(String, String)>,
    tribe_entries: usize,
    archive_unreadable: bool,
    archive_issue: Option<String>,
    truncated: bool,
    cancelled: bool,
}

enum EntryVerifyOutcome {
    Verified { size: u64, crc32: u32 },
    Failed { reason: String, archive_unreadable: bool },
    Cancelled,
}

fn verify_profile_entry_bounded(
    zip: &mut zip::ZipArchive<File>,
    exact_name: &str,
    max_bytes: u64,
    expansion_threshold: u64,
    max_expansion_ratio: u64,
    cancel: &AtomicBool,
) -> EntryVerifyOutcome {
    if !valid_transfer_component(exact_name) {
        return EntryVerifyOutcome::Failed {
            reason: "Profile entry name is unsafe or invalid".into(),
            archive_unreadable: true,
        };
    }
    let mut entry = match zip.by_name(exact_name) {
        Ok(entry) => entry,
        Err(_) => {
            return EntryVerifyOutcome::Failed {
                reason: "Profile entry could not be opened or decrypted in archive".into(),
                archive_unreadable: true,
            };
        }
    };
    if !entry.is_file() || entry.unix_mode().is_some_and(|m| !matches!(m & 0o170_000, 0 | 0o100_000)) {
        return EntryVerifyOutcome::Failed {
            reason: "Profile entry in archive is not a regular file".into(),
            archive_unreadable: true,
        };
    }
    let declared_size = entry.size();
    let compressed_size = entry.compressed_size();
    let expected_crc = entry.crc32();
    if declared_size == 0 {
        return EntryVerifyOutcome::Failed {
            reason: "Profile entry is empty (0 bytes)".into(),
            archive_unreadable: false,
        };
    }
    if declared_size > max_bytes {
        return EntryVerifyOutcome::Failed {
            reason: format!("Profile entry exceeds bounded verification limit ({})", format_size(max_bytes)),
            archive_unreadable: true,
        };
    }
    if declared_size > expansion_threshold && declared_size > compressed_size.saturating_mul(max_expansion_ratio) {
        return EntryVerifyOutcome::Failed {
            reason: "Profile entry exceeds safe compression expansion limits".into(),
            archive_unreadable: true,
        };
    }

    let mut hasher = crc32fast::Hasher::new();
    let mut buf = [0u8; 32 * 1024];
    let mut read_bytes = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return EntryVerifyOutcome::Cancelled;
        }
        match entry.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                read_bytes = read_bytes.saturating_add(n as u64);
                if read_bytes > max_bytes || read_bytes > declared_size {
                    return EntryVerifyOutcome::Failed {
                        reason: "Profile entry expanded beyond its declared size or safety limit".into(),
                        archive_unreadable: true,
                    };
                }
                if read_bytes > expansion_threshold && read_bytes > compressed_size.saturating_mul(max_expansion_ratio) {
                    return EntryVerifyOutcome::Failed {
                        reason: "Profile entry exceeds safe compression expansion limits".into(),
                        archive_unreadable: true,
                    };
                }
                hasher.update(&buf[..n]);
            }
            Err(_) => {
                return EntryVerifyOutcome::Failed {
                    reason: "Profile entry failed CRC or decompression integrity check".into(),
                    archive_unreadable: true,
                };
            }
        }
    }

    if read_bytes != declared_size {
        return EntryVerifyOutcome::Failed {
            reason: "Profile entry size does not match archive header".into(),
            archive_unreadable: true,
        };
    }
    let actual_crc = hasher.finalize();
    if actual_crc != expected_crc {
        return EntryVerifyOutcome::Failed {
            reason: "Profile entry failed CRC-32 integrity verification".into(),
            archive_unreadable: true,
        };
    }
    EntryVerifyOutcome::Verified {
        size: read_bytes,
        crc32: actual_crc,
    }
}

fn inspect_zip_profile(
    path: &Path,
    expected_profile_file: &str,
    expected_profile_bak: &str,
    eos_id: &str,
    cancel: &AtomicBool,
) -> io::Result<ZipInspection> {
    inspect_zip_profile_with_bounds(
        path,
        expected_profile_file,
        expected_profile_bak,
        eos_id,
        MAX_PROFILE_VERIFY_BYTES,
        EXPANSION_CHECK_THRESHOLD,
        MAX_PROFILE_EXPANSION_RATIO,
        cancel,
    )
}

#[allow(clippy::too_many_arguments)]
fn inspect_zip_profile_with_bounds(
    path: &Path,
    expected_profile_file: &str,
    expected_profile_bak: &str,
    eos_id: &str,
    max_profile_bytes: u64,
    expansion_threshold: u64,
    max_expansion_ratio: u64,
    cancel: &AtomicBool,
) -> io::Result<ZipInspection> {
    let meta = fs::symlink_metadata(path)?;
    if is_reparse(&meta) || !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Expected a regular backup archive"));
    }
    let file = File::open(path)?;
    let _read = crate::paths::ArchiveRead::claim(&file)?;
    let stamp = backup::ArchiveStamp::read(&file).ok();
    let mut zip = zip::ZipArchive::new(file).map_err(io::Error::other)?;
    if zip.len() > MAX_ZIP_ENTRIES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Archive exceeds the maximum entry inspection limit",
        ));
    }
    let owner = owner_of(zip.comment()).map(str::to_owned);
    let has_exact_duplicates = zip.has_duplicate_names();

    let mut seen_normalized = HashSet::with_capacity(zip.len().min(4096));
    let mut has_normalized_duplicates = false;
    let mut exact_profile_names = Vec::new();
    let mut other_leads = Vec::new();
    let mut tribe_entries = 0usize;
    let mut name_bytes = 0usize;
    let mut truncated = false;

    for (idx, name_res) in zip.file_names().enumerate() {
        if idx >= MAX_ZIP_ENTRIES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Archive entry limit exceeded"));
        }
        if cancel.load(Ordering::Relaxed) {
            return Ok(ZipInspection {
                stamp: None,
                owner,
                profile: ExactProfileStatus::Missing,
                other_leads,
                tribe_entries,
                archive_unreadable: false,
                archive_issue: None,
                truncated: true,
                cancelled: true,
            });
        }
        let name = name_res.map_err(io::Error::other)?;
        backup::investigation::check_name(&name, &mut name_bytes)?;
        let name = name.into_owned();
        let normalized = name.replace('\\', "/");
        let norm_lower = normalized.to_lowercase();
        if !seen_normalized.insert(norm_lower.clone()) {
            has_normalized_duplicates = true;
        }
        let base = normalized.rsplit('/').next().unwrap_or(&normalized);
        let lower = base.to_lowercase();
        if lower.ends_with(".arktribe") || lower.ends_with(".arktributetribe") {
            tribe_entries += 1;
            continue;
        }
        let is_top_level = !name.contains('/') && !name.contains('\\');
        if is_top_level && lower == expected_profile_file {
            if exact_profile_names.len() < 2 {
                exact_profile_names.push(name);
            }
        } else {
            if !is_top_level && lower == expected_profile_file {
                other_leads.push((name, "Nested .arkprofile entry (not at archive root; uncertain lead)".into()));
            } else if lower == expected_profile_bak {
                other_leads.push((name, "Game .profilebak entry (uncertain lead)".into()));
            } else if norm_lower.starts_with("clusters/") && (lower == eos_id || lower.split('.').next() == Some(eos_id)) {
                other_leads.push((name, "Cluster transfer blob entry inside backup (clue only)".into()));
            } else if lower.contains(eos_id) {
                other_leads.push((name, "Filename substring match only (not a verified top-level .arkprofile)".into()));
            }
            if other_leads.len() > MAX_LEADS_PER_ARCHIVE {
                other_leads.pop();
                truncated = true;
            }
        }
    }

    let mut archive_unreadable = has_exact_duplicates;
    let mut archive_issue = has_exact_duplicates.then(|| "Archive contains duplicate file names".to_string());
    let mut cancelled = false;

    let profile = if has_exact_duplicates {
        if let Some(first) = exact_profile_names.first() {
            ExactProfileStatus::Unverified {
                entry_name: first.clone(),
                reason: "Archive contains duplicate file names (cannot verify profile safely)".into(),
            }
        } else {
            ExactProfileStatus::Missing
        }
    } else if exact_profile_names.len() > 1 {
        archive_unreadable = true;
        archive_issue = Some("Archive contains duplicate case-colliding .arkprofile entries".into());
        ExactProfileStatus::Unverified {
            entry_name: exact_profile_names[0].clone(),
            reason: "Archive contains multiple case-colliding .arkprofile entries for this EOS ID".into(),
        }
    } else if exact_profile_names.len() == 1 && has_normalized_duplicates {
        archive_unreadable = true;
        archive_issue = Some("Archive contains duplicate or case-colliding file names".into());
        ExactProfileStatus::Unverified {
            entry_name: exact_profile_names[0].clone(),
            reason: "Archive contains duplicate or case-colliding file names".into(),
        }
    } else if let [exact_name] = exact_profile_names.as_slice() {
        match verify_profile_entry_bounded(
            &mut zip,
            exact_name,
            max_profile_bytes,
            expansion_threshold,
            max_expansion_ratio,
            cancel,
        ) {
            EntryVerifyOutcome::Verified { size, crc32 } => ExactProfileStatus::Verified {
                name: exact_name.clone(),
                size,
                crc32,
            },
            EntryVerifyOutcome::Failed {
                reason,
                archive_unreadable: bad,
            } => {
                if bad {
                    truncated = true;
                    archive_unreadable = true;
                    archive_issue = Some(reason.clone());
                }
                ExactProfileStatus::Unverified {
                    entry_name: exact_name.clone(),
                    reason,
                }
            }
            EntryVerifyOutcome::Cancelled => {
                cancelled = true;
                ExactProfileStatus::Missing
            }
        }
    } else {
        ExactProfileStatus::Missing
    };

    Ok(ZipInspection {
        stamp,
        owner,
        profile,
        other_leads,
        tribe_entries,
        archive_unreadable,
        archive_issue,
        truncated: truncated || cancelled,
        cancelled,
    })
}

/// Ranks verified candidates by map relevance, time relative to the incident (preferring the
/// closest pre-incident backup when given), then recency and size, and fills in explanations.
pub(super) fn rank_candidates(
    candidates: &mut [BackupCandidate],
    source_endpoint: Option<&str>,
    destination_endpoint: Option<&str>,
    incident_time: Option<NaiveDateTime>,
    now: DateTime<Local>,
) {
    let incident_key = |ts: Option<DateTime<Local>>| -> (u8, i64) {
        match (incident_time, ts) {
            (Some(incident), Some(at)) => {
                let delta = incident.signed_duration_since(at.naive_local()).num_seconds();
                if delta >= 0 {
                    // At or before incident: smallest gap before incident wins.
                    (0, delta)
                } else {
                    // After incident: closest after incident comes after pre-incident copies.
                    (1, delta.saturating_abs())
                }
            }
            (Some(_), None) => (2, i64::MAX),
            (None, Some(at)) => (0, -at.timestamp()),
            (None, None) => (1, i64::MAX),
        }
    };

    candidates.sort_by(|a, b| {
        a.relevance
            .cmp(&b.relevance)
            .then_with(|| incident_key(a.timestamp).cmp(&incident_key(b.timestamp)))
            .then_with(|| b.timestamp.cmp(&a.timestamp))
            .then_with(|| b.entry_size.cmp(&a.entry_size))
            .then_with(|| a.archive_path.cmp(&b.archive_path))
    });

    for candidate in candidates.iter_mut() {
        candidate.elapsed_text = candidate
            .timestamp
            .map_or_else(|| "Unknown age".into(), |ts| format_elapsed(now, ts));

        let map_reason = match candidate.relevance {
            MapRelevance::ExpectedSource => "Matches expected source map",
            MapRelevance::ExpectedDestination => "Matches expected destination map",
            MapRelevance::SameCluster => "On the same cluster",
            MapRelevance::OtherMap => {
                if source_endpoint.is_none() && destination_endpoint.is_none() {
                    "Verified match on local profile"
                } else {
                    "On another local profile"
                }
            }
        };

        let time_reason = match (incident_time, candidate.timestamp) {
            (Some(incident), Some(ts)) => {
                let diff = incident.signed_duration_since(ts.naive_local()).num_seconds();
                if diff >= 0 {
                    format!("predates incident time by {}", format_seconds(diff as u64))
                } else {
                    format!("recorded {} after incident time", format_seconds(diff.unsigned_abs()))
                }
            }
            (_, Some(_)) => format!("newest verified copy ({})", candidate.elapsed_text),
            (_, None) => "timestamp unavailable".into(),
        };

        candidate.selection_reason = format!("{map_reason}, {time_reason}");
        candidate.progress_note = match candidate.timestamp {
            Some(ts) => format!(
                "Progress saved after {} may be absent; actual gameplay changes cannot be inferred from the archive alone.",
                when_text(Some(ts))
            ),
            None => "Progress saved after this archive was created may be absent.".into(),
        };
    }
}

/// Evaluates whether the evidence is clean or blocked before any restore review.
pub(super) fn assess_readiness(report: &InvestigationReport, request: &InvestigationRequest) -> RecoveryReadiness {
    let mut blockers = Vec::new();

    if report.truncated || report.issues.iter().any(|issue| issue.kind == SourceIssueKind::Truncated) {
        blockers.push(RecoveryBlocker {
            title: "Incomplete investigation".into(),
            detail: "The scan reached a limit. Review the omitted evidence before considering a restore.".into(),
        });
    }

    if !valid_id(&report.eos_id) {
        blockers.push(RecoveryBlocker {
            title: "Unverified player identity".into(),
            detail: ID_HELP.into(),
        });
    }

    if !report.transfer_clues.is_empty() {
        blockers.push(RecoveryBlocker {
            title: "Possible in-flight transfer".into(),
            detail: format!(
                "Found {} in cluster transfer storage. Confirm transfer state before restoring any profile.",
                plural(report.transfer_clues.len(), "transfer file clue")
            ),
        });
    }

    let non_empty_active_copies: Vec<&LiveProfileFinding> = report
        .live_profiles
        .iter()
        .filter(|p| p.kind == LiveProfileKind::ActiveArkProfile && p.size > 0)
        .collect();
    if non_empty_active_copies.len() > 1 {
        let maps: Vec<String> = non_empty_active_copies.iter().map(|p| p.server_names.join(", ")).collect();
        blockers.push(RecoveryBlocker {
            title: "Conflicting live survivor copies".into(),
            detail: format!(
                "Non-empty .arkprofile files currently exist on multiple save roots: {}. Review which copy is authoritative before restoring.",
                maps.join("; ")
            ),
        });
    }

    if report.issues.iter().any(|issue| issue.kind == SourceIssueKind::SaveJournal)
        || report.live_profiles.iter().any(|finding| finding.save_in_progress)
    {
        blockers.push(RecoveryBlocker {
            title: "Save journal present".into(),
            detail: "A save may still be in progress or may have been interrupted. Confirm the save is stable and rescan.".into(),
        });
    }

    if request.profiles.iter().any(|profile| profile.online_now) {
        blockers.push(RecoveryBlocker {
            title: "Survivor is online".into(),
            detail: "Wait for the survivor to disconnect and rescan before reviewing a restore.".into(),
        });
    }

    let relevant_running: Vec<&str> = request
        .profiles
        .iter()
        .filter(|p| {
            p.live_state == State::Busy
                || (p.live_state != State::Stopped
                    && (request.source_endpoint.as_deref() == Some(p.endpoint.as_str())
                        || request.destination_endpoint.as_deref() == Some(p.endpoint.as_str())
                        || report.candidates.iter().any(|c| c.endpoint == p.endpoint)
                        || report
                            .live_profiles
                            .iter()
                            .any(|l| l.endpoints.contains(&p.endpoint) && (l.server_running || l.save_in_progress))))
        })
        .map(|p| p.name.as_str())
        .collect();
    if !relevant_running.is_empty() {
        blockers.push(RecoveryBlocker {
            title: "Relevant servers are still running".into(),
            detail: format!(
                "{} still active or busy. Wait for file operations to finish, stop the affected cluster and rescan.",
                relevant_running.join(", ")
            ),
        });
    }

    let incomplete_issues: Vec<&SourceIssue> = report
        .issues
        .iter()
        .filter(|issue| {
            matches!(
                issue.kind,
                SourceIssueKind::UnverifiedRun
                    | SourceIssueKind::Unreachable
                    | SourceIssueKind::SymlinkSkipped
                    | SourceIssueKind::Unreadable
            )
        })
        .collect();
    if !incomplete_issues.is_empty() || report.unreadable_archives > 0 || report.cancelled {
        blockers.push(RecoveryBlocker {
            title: "Incomplete or unreadable sources".into(),
            detail: if report.cancelled {
                "Investigation was cancelled before every location was checked. Run a full scan before reviewing a restore.".into()
            } else {
                format!(
                    "{} source warning(s) and {} unreadable archive(s) were encountered. Resolve offline or unreadable locations and rescan.",
                    incomplete_issues.len(),
                    report.unreadable_archives
                )
            },
        });
    }

    if report.candidates.is_empty() {
        blockers.push(RecoveryBlocker {
            title: "No verified backup candidate".into(),
            detail: "No readable archive with matching ownership and a non-empty exact .arkprofile entry was found.".into(),
        });
    }

    RecoveryReadiness { blockers }
}

/// Builds a safe, secret-free plain-text summary of the investigation report for copying.
pub(super) fn plain_summary(report: &InvestigationReport) -> String {
    let mut lines = Vec::new();
    lines.push(format!("Lost character investigation (read-only) for EOS ID: {}", report.eos_id));
    if !report.account_names.is_empty() {
        lines.push(format!("Account names: {}", report.account_names.join(", ")));
    }
    if !report.survivor_names.is_empty() {
        lines.push(format!("Known survivor names: {}", report.survivor_names.join(", ")));
    }
    lines.push(format!("Scanned: {}", when_text(Some(report.scanned_at))));
    lines.push(format!(
        "Coverage: {} profiles, {} save roots, {} cluster folders, {} backup roots, {} archives inspected, {} unreadable",
        report.profiles_checked,
        report.save_roots_checked,
        report.cluster_roots_checked,
        report.backup_roots_checked,
        report.archives_inspected,
        report.unreadable_archives
    ));
    if report.readiness.is_blocked() {
        lines.push("Readiness: Blocked before restore review".into());
        for b in &report.readiness.blockers {
            lines.push(format!("  Blocker: {}: {}", b.title, b.detail));
        }
    } else {
        lines.push("Readiness: Prerequisites clear for manual restore review on Backups".into());
    }
    if let Some(best) = report.candidates.first() {
        lines.push(format!(
            "Top candidate: {} on {} ({}) from {} ({})",
            best.source.label(),
            best.server_name,
            map_name(&best.map),
            when_text(best.timestamp),
            best.selection_reason
        ));
    }
    lines.join("\n")
}

fn push_unique_ci(list: &mut Vec<String>, candidate: &str) {
    let trimmed = candidate.trim();
    if trimmed.is_empty() {
        return;
    }
    if !list.iter().any(|existing| existing.eq_ignore_ascii_case(trimmed)) {
        list.push(trimmed.to_string());
    }
}

fn non_empty_or<'a>(value: &'a str, fallback: &'a str) -> &'a str {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        fallback
    } else {
        trimmed
    }
}

fn parse_seen_local(text: &str) -> Option<DateTime<Local>> {
    use chrono::TimeZone;
    let trimmed = text.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Local));
    }
    let dt = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M").ok()?;
    Local.from_local_datetime(&dt).earliest()
}

pub(super) fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn format_elapsed(now: DateTime<Local>, at: DateTime<Local>) -> String {
    let secs = now.signed_duration_since(at).num_seconds();
    if secs < 0 {
        format!("{} ahead of local clock", format_seconds(secs.unsigned_abs()))
    } else if secs < 60 {
        "less than a minute ago".into()
    } else {
        format!("{} ago", format_seconds(secs as u64))
    }
}

fn format_seconds(secs: u64) -> String {
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = (secs % 3_600) / 60;
    if days > 0 {
        if hours > 0 {
            format!("{days}d {hours}h")
        } else {
            format!("{days}d")
        }
    } else if hours > 0 {
        if mins > 0 {
            format!("{hours}h {mins}m")
        } else {
            format!("{hours}h")
        }
    } else {
        format!("{}m", mins.max(1))
    }
}

/// Rendering context for local desktop vs connected host O10 survivor investigation.
#[derive(Default)]
pub(super) struct InvestigationUiContext<'a> {
    pub(super) remote_host: Option<&'a str>,
    pub(super) remote_busy: Option<&'a str>,
    pub(super) remote_error: Option<&'a str>,
    pub(super) capability_refusal: Option<&'a str>,
    pub(super) backups_refusal: Option<&'a str>,
    pub(super) player_backups_refusal: Option<&'a str>,
    pub(super) can_verify_download: bool,
    pub(super) can_review_host: bool,
}

/// Actions emitted by the O10 read-only UI for the parent `Players` page.
pub(super) enum InvestigationAction {
    ConfirmRecovery,
    ReviewHost {
        endpoint: String,
        map: String,
        archive: String,
        entry: String,
        revision: String,
        crc: String,
        incident: String,
    },
    /// Start or rerun the read-only investigation with current inputs.
    RunScan,
    /// Cancel an in-flight investigation (local worker or remote host request).
    CancelScan,
    /// Run a strictly read-only O4 archive verification drill against a local world backup candidate.
    VerifyLocalArchive {
        endpoint: String,
        map: String,
        archive_path: PathBuf,
    },
    /// Open the target server's Backups -> Test a download O4 verifier (connected host only).
    OpenDownloadVerifier {
        endpoint: String,
        map: String,
    },
    /// Open the target server's Backups page (read-only navigation; never mutates player files).
    OpenServerBackups {
        endpoint: String,
        map: String,
        player_tab: bool,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::ui) struct InvestigationInputs {
    anchor: Option<String>,
    eos_id: String,
    source_endpoint: Option<String>,
    destination_endpoint: Option<String>,
    incident_time: String,
    scope: InvestigationScope,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CandidateVerificationKey {
    archive_path: PathBuf,
    endpoint: String,
    map: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CandidateVerificationOutcome {
    /// Full read-only O4 archive verification ran and passed.
    Verified(String, Option<backup::ArchiveStamp>),
    /// Full read-only O4 archive verification ran and the archive failed verification.
    ArchiveFailed(String),
    /// Verification could not be started (for example, a UNC/network path); archive was not tested.
    Unavailable(String),
}

struct ActiveVerification {
    key: CandidateVerificationKey,
    worker: crate::offsite::ClientArchiveTest,
}

fn is_unc_path(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    raw.starts_with(r"\\") || raw.starts_with("//")
}

fn format_verification_start_error(archive_path: &Path, why: &str) -> String {
    if is_unc_path(archive_path) || why.contains("local drive") {
        format!("Could not start verification on a network/UNC path (archive not tested): {why}")
    } else {
        format!("Could not start verification (archive not tested): {why}")
    }
}

struct PendingJob {
    generation: u64,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<WorkerMessage>,
    phase: String,
    done: usize,
    total: usize,
}

/// Scan and review evidence stays in memory. Only explicit confirmation starts a restore.
#[derive(Default)]
pub(super) struct InvestigationState {
    sidebar: Option<String>,
    scan_started: Option<std::time::Instant>,
    last_frame: Option<u64>,
    recovery: recovery::Recovery,
    scanned: Option<InvestigationRequest>,
    pub(super) eos_id_input: String,
    pub(super) known_names: Vec<String>,
    pub(super) source_endpoint: Option<String>,
    pub(super) destination_endpoint: Option<String>,
    pub(super) incident_time_input: String,
    pub(super) scope: InvestigationScope,
    pub(super) report: Option<InvestigationReport>,
    pub(super) input_error: Option<String>,
    show_uncertain: bool,
    show_timeline: bool,
    generation: u64,
    pending: Option<PendingJob>,
    report_inputs: Option<InvestigationInputs>,
    verification: Option<ActiveVerification>,
    verification_outcomes: std::collections::HashMap<CandidateVerificationKey, CandidateVerificationOutcome>,
    worker: Background,
}

impl InvestigationState {
    pub(super) fn set_sidebar(&mut self, endpoint: Option<&str>) -> bool {
        let changed = self.sidebar.is_some()
            && self.sidebar.as_deref() != endpoint
            && self.scope == InvestigationScope::ClusterOrAll
            && self.source_endpoint.is_none()
            && self.destination_endpoint.is_none();
        if changed {
            self.cancel_in_flight();
        }
        self.sidebar = endpoint.map(str::to_owned);
        changed
    }

    pub(in crate::ui) fn current_inputs(&self) -> InvestigationInputs {
        InvestigationInputs {
            anchor: if self.scope == InvestigationScope::ClusterOrAll
                && self.source_endpoint.is_none()
                && self.destination_endpoint.is_none()
            {
                self.sidebar.clone()
            } else {
                None
            },
            eos_id: self.eos_id_input.trim().to_ascii_lowercase(),
            source_endpoint: self.source_endpoint.clone(),
            destination_endpoint: self.destination_endpoint.clone(),
            incident_time: self.incident_time_input.trim().to_owned(),
            scope: self.scope,
        }
    }

    pub(super) fn begin_host_scan(&mut self) {
        self.invalidate_report();
        self.report_inputs = Some(self.current_inputs());
    }

    /// Drops any displayed report and per-candidate O4 verification state tied to it.
    pub(super) fn invalidate_report(&mut self) {
        self.scan_started = None;
        self.scanned = None;
        self.recovery.reset_review();
        self.report = None;
        self.report_inputs = None;
        self.cancel_verification();
        self.verification_outcomes.clear();
    }

    /// Invalidates any report or in-flight local scan when inputs diverge from those it ran with.
    /// Returns `true` if inputs diverged from the active/recorded scan inputs.
    pub(super) fn invalidate_if_inputs_changed(&mut self) -> bool {
        let current = self.current_inputs();
        let diverged = match &self.report_inputs {
            Some(recorded) => *recorded != current,
            None => self
                .report
                .as_ref()
                .is_some_and(|report| !report.eos_id.eq_ignore_ascii_case(&current.eos_id)),
        };
        if diverged {
            let eos_changed = self
                .report_inputs
                .as_ref()
                .is_some_and(|recorded| recorded.eos_id != current.eos_id)
                || self
                    .report
                    .as_ref()
                    .is_some_and(|report| !report.eos_id.eq_ignore_ascii_case(&current.eos_id));
            if eos_changed {
                self.known_names.clear();
            }
            self.input_error = None;
            self.cancel_in_flight();
        }
        diverged
    }

    /// Pre-populates the investigation form from O6 or a player menu and cancels any older scan.
    pub(super) fn prefill(
        &mut self,
        eos_id: String,
        names: Vec<String>,
        source_endpoint: Option<String>,
        destination_endpoint: Option<String>,
    ) {
        self.cancel_in_flight();
        self.eos_id_input = eos_id.trim().to_lowercase();
        self.known_names = names;
        self.source_endpoint = source_endpoint;
        self.destination_endpoint = destination_endpoint;
        self.input_error = None;
        self.show_timeline = true;
    }

    pub(super) fn cancel_in_flight(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(job) = self.pending.take() {
            job.cancel.store(true, Ordering::Relaxed);
        }
        self.invalidate_report();
    }

    pub(super) fn cancel_verification(&mut self) {
        if let Some(ver) = self.verification.take() {
            ver.worker.cancel();
        }
    }

    /// Starts a read-only O4 archive verification drill against a local world backup candidate.
    /// Writes no receipts, touches no live server files, and performs no restore.
    pub(super) fn start_candidate_verification(&mut self, archive_path: PathBuf, endpoint: String, map: String) {
        self.recovery.reset_review();
        self.cancel_verification();
        let key = CandidateVerificationKey {
            archive_path,
            endpoint,
            map,
        };
        match crate::offsite::ClientArchiveTest::start(&key.archive_path, String::new(), &key.map, &key.endpoint) {
            Ok(worker) => {
                self.verification = Some(ActiveVerification { key, worker });
            }
            Err(why) => {
                if !matches!(
                    self.verification_outcomes.get(&key),
                    Some(CandidateVerificationOutcome::ArchiveFailed(_))
                ) {
                    let detail = format_verification_start_error(&key.archive_path, &why);
                    self.verification_outcomes
                        .insert(key, CandidateVerificationOutcome::Unavailable(detail));
                }
            }
        }
    }

    /// Clears all in-memory state and cancels any worker on access change (e.g. remote client mode).
    pub(super) fn clear_for_access_change(&mut self) {
        self.cancel_in_flight();
        self.sidebar = None;
        self.eos_id_input.clear();
        self.known_names.clear();
        self.source_endpoint = None;
        self.destination_endpoint = None;
        self.incident_time_input.clear();
        self.input_error = None;
    }

    /// Starts a read-only worker investigation for `request`.
    pub(super) fn start_worker(&mut self, request: InvestigationRequest, ctx: &egui::Context) {
        self.cancel_in_flight();
        self.scan_started = Some(std::time::Instant::now());
        self.scanned = Some(request.clone());
        self.report_inputs = Some(self.current_inputs());
        let generation = self.generation;
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        self.pending = Some(PendingJob {
            generation,
            cancel,
            rx,
            phase: "Preparing read-only scan".into(),
            done: 0,
            total: request.profiles.len(),
        });
        self.worker.run(move |done_token| {
            let progress_tx = tx.clone();
            let progress_ctx = ctx.clone();
            let report = run_investigation(&request, &stop, |phase, done, total| {
                let _ = progress_tx.send(WorkerMessage::Progress { phase, done, total });
                progress_ctx.request_repaint();
            });
            drop(done_token);
            let _ = tx.send(WorkerMessage::Done(Box::new(report)));
            ctx.request_repaint();
        });
    }

    /// Polls any in-flight worker progress or completion and O4 verification workers, dropping obsolete generations.
    pub(super) fn poll(&mut self) {
        let finished_ver = self
            .verification
            .as_ref()
            .and_then(|ver| ver.worker.poll_result().map(|res| (ver.key.clone(), res)));
        if let Some((key, (outcome, detail, stamp))) = finished_ver {
            use crate::offsite::ArchiveOutcome;
            self.verification = None;
            let update = match outcome {
                ArchiveOutcome::Failed => Some(CandidateVerificationOutcome::ArchiveFailed(detail)),
                ArchiveOutcome::Verified => Some(CandidateVerificationOutcome::Verified(detail, stamp)),
                ArchiveOutcome::Unavailable
                    if !matches!(
                        self.verification_outcomes.get(&key),
                        Some(CandidateVerificationOutcome::ArchiveFailed(_))
                    ) =>
                {
                    Some(CandidateVerificationOutcome::Unavailable(detail))
                }
                ArchiveOutcome::Unavailable | ArchiveOutcome::Cancelled => None,
            };
            if let Some(result) = update {
                self.verification_outcomes.insert(key, result);
            }
        }
        let current_inputs = self.current_inputs();
        let Some(job) = self.pending.as_mut() else {
            return;
        };
        let expected_gen = self.generation;
        let mut finished = false;
        loop {
            match job.rx.try_recv() {
                Ok(WorkerMessage::Progress { phase, done, total }) => {
                    if job.generation == expected_gen {
                        job.phase = phase;
                        job.done = done;
                        job.total = total;
                    }
                }
                Ok(WorkerMessage::Done(report)) => {
                    if job.generation == expected_gen {
                        let inputs_match = self.report_inputs.as_ref().is_none_or(|recorded| *recorded == current_inputs);
                        if inputs_match {
                            self.report = Some(*report);
                            if self.report_inputs.is_none() {
                                self.report_inputs = Some(current_inputs);
                            }
                        }
                    }
                    finished = true;
                    break;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    finished = true;
                    break;
                }
            }
        }
        if finished {
            self.pending = None;
        }
    }

    /// Draws the O10 "Find survivor" tab (local desktop default).
    pub(super) fn show(
        &mut self,
        ui: &mut Ui,
        profiles: &[(String, String, String)], // (endpoint, server_name, map)
    ) -> Option<InvestigationAction> {
        self.show_with_context(ui, profiles, &InvestigationUiContext::default())
    }

    /// Draws the O10 "Find survivor" tab for either local desktop or a connected host (read-only).
    pub(super) fn show_with_context(
        &mut self,
        ui: &mut Ui,
        profiles: &[(String, String, String)], // (endpoint, server_name, map)
        ctx: &InvestigationUiContext<'_>,
    ) -> Option<InvestigationAction> {
        let is_remote = ctx.remote_host.is_some();
        if !is_remote {
            let frame = ui.ctx().cumulative_frame_nr();
            if self.last_frame.replace(frame).is_some_and(|prior| frame.saturating_sub(prior) > 1) {
                self.recovery.reset_review();
            }
            if let Some(action) = self.recovery_status(ui) {
                return action;
            }
            self.poll();
            if self.verification.is_some() {
                ui.ctx().request_repaint_after(no_faster(Duration::from_millis(250)));
            }
        } else if ctx.remote_busy.is_some() {
            // A remote scan is in flight: never show a prior report alongside it.
            self.report = None;
            self.cancel_verification();
            self.verification_outcomes.clear();
            if self.report_inputs.is_none() {
                self.report_inputs = Some(self.current_inputs());
            }
        } else if ctx.remote_error.is_some() {
            // A failed or timed-out remote scan must not leave a prior report on screen.
            self.invalidate_report();
        }

        // Anchor inputs for a report delivered externally (e.g. remote Done) when its EOS ID matches;
        // otherwise discard any mismatched report.
        if self.report_inputs.is_none() {
            if let Some(eos_matches) = self
                .report
                .as_ref()
                .map(|report| report.eos_id.eq_ignore_ascii_case(self.eos_id_input.trim()))
            {
                if eos_matches {
                    self.report_inputs = Some(self.current_inputs());
                } else {
                    self.invalidate_report();
                }
            }
        }

        // Keep source/destination selections valid if a profile was removed.
        if let Some(ep) = &self.source_endpoint {
            if !profiles.iter().any(|(p, _, _)| p == ep) {
                self.source_endpoint = None;
            }
        }
        if let Some(ep) = &self.destination_endpoint {
            if !profiles.iter().any(|(p, _, _)| p == ep) {
                self.destination_endpoint = None;
            }
        }

        let mut action = None;
        if self.invalidate_if_inputs_changed() && is_remote && ctx.remote_busy.is_some() {
            action = Some(InvestigationAction::CancelScan);
        }

        egui::ScrollArea::vertical().id_salt("survivor-investigation").auto_shrink(false).show(ui, |ui| {
        card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                card_title(ui, "Survivor search");
                pill(ui, "Read only", GOOD);
                if let Some(host) = ctx.remote_host {
                    ui.colored_label(MUTED, format!("On {host}"));
                }
            });
            ui.colored_label(MUTED, "Check saves, cluster transfers and backups for a missing survivor. Scanning and verification leave files unchanged.");

            if let Some(why) = ctx.capability_refusal {
                ui.add_space(4.0);
                banner(
                    ui,
                    MUTED,
                    &format!("{why} Open Players -> Find survivor on the host computer, or update the host to enable remote survivor investigation."),
                    None,
                );
            }

            ui.add_space(4.0);

            ui.horizontal_wrapped(|ui| {
                ui.strong("EOS ID");
                let edited = ui
                    .add(
                        egui::TextEdit::singleline(&mut self.eos_id_input)
                            .hint_text("Paste the 32-character account ID")
                            .desired_width(ui.available_width().min(398.0))
                    )
                    .changed();
                if edited {
                    self.input_error = None;
                }
                let trimmed = self.eos_id_input.trim();
                let id_ok = valid_id(trimmed);
                if id_ok {
                    pill(ui, "Valid format", GOOD);
                } else if !trimmed.is_empty() {
                    ui.label(RichText::new(ID_HELP).size(scale::SMALL).color(BAD));
                }
            });

            if self.eos_id_input.is_empty() {
                ui.colored_label(MUTED, "Missing the ID? Open All servers, find the player and choose Investigate survivor.");
            }
        });
        card(ui, |ui| {
            card_title(ui, "Transfer details");
            ui.colored_label(MUTED, "Add what you know to help rank possible matches. Leave unknown servers set to Any server.");
            ui.add_space(6.0);
            let width = if ui.available_width() >= 550.0 {
                (ui.available_width() - ui.spacing().item_spacing.x) / 2.0 - 1.0
            } else { ui.available_width() };
            ui.horizontal_wrapped(|ui| {
                for (id, title, choice) in [
                    ("o10-source-map", "Expected source", &mut self.source_endpoint),
                    ("o10-dest-map", "Expected destination", &mut self.destination_endpoint),
                ] {
                    ui.vertical(|ui| {
                        ui.set_width(width);
                        ui.label(title);
                        let label = choice.as_deref()
                            .and_then(|ep| profiles.iter().find(|(p, _, _)| p == ep))
                            .map_or_else(|| "Any server".to_string(), |(_, name, map)| format!("{name} ({})", map_name(map)));
                        egui::ComboBox::from_id_salt(id).width(width).truncate().selected_text(label)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(choice, None, "Any server");
                                for (ep, name, map) in profiles {
                                    ui.selectable_value(choice, Some(ep.clone()), format!("{name} ({})", map_name(map)));
                                }
                            });
                    });
                }
            });
            ui.horizontal_wrapped(|ui| {
                ui.vertical(|ui| {
                    ui.set_width(width);
                    ui.label("Transfer time (optional, local time)");
                    if ui.add(egui::TextEdit::singleline(&mut self.incident_time_input)
                        .hint_text("YYYY-MM-DD HH:MM").desired_width(f32::INFINITY)).changed() {
                        self.input_error = None;
                    }
                });
                ui.vertical(|ui| {
                    ui.set_width(width);
                    ui.label("Search scope");
                    egui::ComboBox::from_id_salt("o10-scope").width(width).truncate()
                        .selected_text(self.scope.label(is_remote))
                        .show_ui(ui, |ui| {
                            for choice in [InvestigationScope::ClusterOrAll, InvestigationScope::AllLocalServers] {
                                ui.selectable_value(&mut self.scope, choice, choice.label(is_remote));
                            }
                        });
                });
            });

            if self.invalidate_if_inputs_changed() && is_remote && ctx.remote_busy.is_some() {
                action = Some(InvestigationAction::CancelScan);
            }

            if let Some(err) = &self.input_error {
                banner(ui, BAD, err, None);
            }
            if let Some(err) = ctx.remote_error {
                banner(ui, BAD, err, None);
            }

            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                let id_ok = valid_id(self.eos_id_input.trim());
                let busy = if is_remote {
                    ctx.remote_busy.is_some()
                } else {
                    self.pending.is_some()
                };
                if !busy {
                    let can_run = id_ok && !profiles.is_empty() && ctx.capability_refusal.is_none();
                    let disabled_why = if let Some(why) = ctx.capability_refusal {
                        why
                    } else if profiles.is_empty() {
                        if is_remote {
                            "No servers are listed on this host"
                        } else {
                            "Add a local server first"
                        }
                    } else {
                        ID_HELP
                    };
                    let label = if self.report.is_some() { "Scan again" } else { "Investigate" };
                    let run_btn = ui.add_enabled(can_run, crate::ui::theme::styled(label, crate::ui::theme::Look::Primary));
                    if run_btn.on_disabled_hover_text(disabled_why).clicked() {
                        self.begin_host_scan();
                        action = Some(InvestigationAction::RunScan);
                    }
                } else {
                    if primary(ui, "Cancel scan").clicked() {
                        self.invalidate_report();
                        if is_remote {
                            action = Some(InvestigationAction::CancelScan);
                        } else {
                            self.cancel_in_flight();
                        }
                    }
                    if let Some(status) = ctx.remote_busy {
                        busy_line(ui, RichText::new(status).color(MUTED));
                    } else if let Some(job) = &self.pending {
                        let status = if job.total > 0 {
                            format!("{} ({} of {})", job.phase, job.done.min(job.total), job.total)
                        } else {
                            job.phase.clone()
                        };
                        busy_line(ui, RichText::new(status).color(MUTED));
                    }
                }
                if let Some(report) = &self.report {
                    if ui.button("Copy summary").clicked() {
                        ui.ctx().copy_text(plain_summary(report));
                    }
                }
            });
        });

        let Some(report) = self.report.clone() else { return; };
        ui.add_space(6.0);
                if report.cancelled {
                    banner(
                        ui,
                        WARN,
                        "Investigation was cancelled before every location finished. Partial findings are shown below.",
                        None,
                    );
                }
                if report.timed_out {
                    banner(
                        ui,
                        WARN,
                        "The host scan reached its time limit before inspecting every location. Narrow the scope or rescan when the cluster is stopped.",
                        None,
                    );
                }

                // Readiness and identity summary card.
                let rescan = if is_remote {
                    None
                } else if self.scan_started.is_some_and(|at| at.elapsed() > Duration::from_secs(300)) {
                    Some("This scan is over five minutes old. Scan again before restoring a survivor.")
                } else if self.scanned.as_ref().is_some_and(|r| r.profiles.iter().any(|p| p.live_state != State::Stopped)) {
                    Some("Stop every map in this scan and scan again before restoring a survivor.")
                } else {
                    None
                };
                if rescan.is_some() {
                    self.recovery.reset_review();
                }
                card(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        card_title(ui, "Identity and recovery readiness");
                        if report.readiness.is_blocked() {
                            pill(ui, "Restore review blocked", WARN);
                        } else if rescan.is_some() {
                            pill(ui, "Rescan required", WARN);
                        } else {
                            pill(ui, "Ready for manual restore review", GOOD);
                        }
                        if report.truncated {
                            pill(ui, "Results truncated", WARN);
                        }
                    });
                    ui.label(RichText::new(format!("Account identity (EOS ID): {}", report.eos_id)).monospace().color(TEXT));
                    if !report.account_names.is_empty() {
                        ui.label(
                            RichText::new(format!("Account names: {}", report.account_names.join(", ")))
                                .size(scale::SMALL)
                                .color(MUTED),
                        );
                    }
                    if !report.survivor_names.is_empty() {
                        ui.label(
                            RichText::new(format!("Known survivor names: {}", report.survivor_names.join(", ")))
                                .size(scale::SMALL)
                                .color(MUTED),
                        );
                    }
                    ui.label(
                        RichText::new(format!(
                            "Checked {} profiles, {} save roots, {} cluster folders, {} backup roots, {} archives ({} unreadable). Tribe files seen separately: {}.",
                            report.profiles_checked,
                            report.save_roots_checked,
                            report.cluster_roots_checked,
                            report.backup_roots_checked,
                            report.archives_inspected,
                            report.unreadable_archives,
                            report.tribe_files_seen
                        ))
                        .size(scale::SMALL)
                        .color(MUTED),
                    );
                    ui.label(
                        RichText::new(
                            "Account identity, survivor .arkprofile files and tribe files are tracked separately. A missing .arkprofile file alone does not prove character loss.",
                        )
                        .size(scale::SMALL)
                        .color(MUTED),
                    );

                    if report.readiness.is_blocked() {
                        ui.add_space(4.0);
                        for blocker in &report.readiness.blockers {
                            banner(ui, WARN, &format!("{}: {}", blocker.title, blocker.detail), None);
                        }
                    } else if let Some(why) = rescan {
                        banner(ui, WARN, why, None);
                    } else {
                        ui.add_space(4.0);
                        banner(
                            ui,
                            GOOD,
                            if report.remote_host.is_some() {
                                "No scan blockers found. Test the archive in Backups before reviewing a restore on the host."
                            } else {
                                "No scan blockers found. Verify a world backup below to review recovery. After restoring, check the survivor in game."
                            },
                            None,
                        );
                    }
                });

                ui.add_space(6.0);

                // Source coverage warnings.
                if !report.issues.is_empty() {
                    card(ui, |ui| {
                        card_title(ui, &format!("Coverage notices ({})", report.issues.len()));
                        for issue in &report.issues {
                            let colour = match issue.kind {
                                SourceIssueKind::RunningOrLocked | SourceIssueKind::SaveJournal | SourceIssueKind::Truncated => WARN,
                                SourceIssueKind::UnverifiedRun
                                | SourceIssueKind::Unreachable
                                | SourceIssueKind::SymlinkSkipped
                                | SourceIssueKind::Unreadable => BAD,
                            };
                            let where_text = issue
                                .path
                                .as_ref()
                                .map(|p| format!(" ({})", p.display()))
                                .unwrap_or_default();
                            ui.label(
                                RichText::new(format!("{}: {}{where_text}", issue.scope, issue.detail))
                                    .size(scale::SMALL)
                                    .color(colour),
                            );
                        }
                    });
                    ui.add_space(6.0);
                }

                // Live profile files and cluster transfer clues.
                card(ui, |ui| {
                    card_title(ui, &format!("Current profile files ({})", report.live_profiles.len()));
                    if report.live_profiles.is_empty() {
                        ui.label(
                            RichText::new(
                                "No matching .arkprofile or .profilebak file was found in the inspected save folders. The survivor may be uploaded in cluster storage or on another map.",
                            )
                            .color(MUTED),
                        );
                    } else {
                        for live in &report.live_profiles {
                            ui.push_id(("o10-live", &live.endpoints, &live.path), |ui| {
                                entry_row(ui, |ui| {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(RichText::new(live.server_names.join(", ")).strong().color(TEXT));
                                        ui.label(RichText::new(map_name(&live.map)).color(MUTED));
                                        pill(
                                            ui,
                                            match live.kind {
                                                LiveProfileKind::ActiveArkProfile => "Active .arkprofile",
                                                LiveProfileKind::GameBackupProfileBak => ".profilebak",
                                            },
                                            if live.size > 0 { LINK } else { WARN },
                                        );
                                        if live.server_running {
                                            pill(ui, "Server running", WARN);
                                        }
                                        if live.save_in_progress {
                                            pill(ui, "Save in progress", WARN);
                                        }
                                    });
                                    let file_label = if report.remote_host.is_some() { "file" } else { "path" };
                                    ui.label(
                                        RichText::new(format!(
                                            "Size: {}, modified: {}, {file_label}: {}",
                                            format_size(live.size),
                                            when_text(live.modified),
                                            live.path.display()
                                        ))
                                        .size(scale::SMALL)
                                        .color(MUTED),
                                    );
                                    if let Some(cfg_path) = &live.configured_differs {
                                        ui.label(
                                            RichText::new(format!("Configured path differs: {}", cfg_path.display()))
                                                .size(scale::SMALL)
                                                .color(WARN),
                                        );
                                    } else if let Some(note) = &live.path_differs_note {
                                        ui.label(RichText::new(note).size(scale::SMALL).color(WARN));
                                    }
                                });
                            });
                            ui.add_space(4.0);
                        }
                    }

                    ui.add_space(6.0);
                    card_title(ui, &format!("Cluster transfer clues ({})", report.transfer_clues.len()));
                    if report.transfer_clues.is_empty() {
                        ui.label(
                            RichText::new("No files matching this EOS ID were found in the inspected cluster transfer folders.")
                                .color(MUTED),
                        );
                    } else {
                        for clue in &report.transfer_clues {
                            entry_row(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(RichText::new(format!("Cluster {}", clue.cluster_id)).strong().color(TEXT));
                                    pill(ui, "Transfer clue only", WARN);
                                    if clue.any_server_running {
                                        pill(ui, "Cluster server running", WARN);
                                    }
                                });
                                ui.label(
                                    RichText::new(format!(
                                        "File: {}, size: {}, modified: {}, servers: {}",
                                        clue.file_name,
                                        format_size(clue.size),
                                        when_text(clue.modified),
                                        clue.server_names.join(", ")
                                    ))
                                    .size(scale::SMALL)
                                    .color(MUTED),
                                );
                                if let Some(cfg_path) = &clue.configured_differs {
                                    ui.label(
                                        RichText::new(format!("Configured cluster path differs: {}", cfg_path.display()))
                                            .size(scale::SMALL)
                                            .color(WARN),
                                    );
                                } else if let Some(note) = &clue.path_differs_note {
                                    ui.label(RichText::new(note).size(scale::SMALL).color(WARN));
                                }
                            });
                            ui.add_space(4.0);
                        }
                    }
                });

                ui.add_space(6.0);

                // Verified backup candidates.
                card(ui, |ui| {
                    card_title(ui, &format!("Verified backup candidates ({})", report.candidates.len()));
                    if report.candidates.is_empty() {
                        ui.label(
                            RichText::new(
                                "No verified backup candidates matched this EOS ID with readable archive integrity and matching server ownership.",
                            )
                            .color(MUTED),
                        );
                    } else {
                        for (idx, candidate) in report.candidates.iter().enumerate() {
                            let ver_key = CandidateVerificationKey {
                                archive_path: candidate.archive_path.clone(),
                                endpoint: candidate.endpoint.clone(),
                                map: candidate.map.clone(),
                            };
                            let ver_running_here = self.verification.as_ref().is_some_and(|v| v.key == ver_key);
                            let ver_outcome_here = self.verification_outcomes.get(&ver_key).cloned();
                            let ver_running_any = self.verification.is_some();
                            let ver_failed_here = matches!(ver_outcome_here, Some(CandidateVerificationOutcome::ArchiveFailed(_)));

                            ui.push_id(("o10-candidate", idx, &candidate.archive_path), |ui| {
                                entry_row(ui, |ui| {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(
                                            RichText::new(format!("#{} {}", idx + 1, candidate.server_name))
                                                .strong()
                                                .color(TEXT),
                                        );
                                        ui.label(RichText::new(map_name(&candidate.map)).color(MUTED));
                                        if !candidate.cluster_id.trim().is_empty() {
                                            pill(ui, &format!("Cluster {}", candidate.cluster_id), LINK);
                                        }
                                        pill(ui, candidate.source.label(), LINK);
                                        if candidate.manual {
                                            pill(ui, "Manual", GOOD);
                                        }
                                        if let Some(crc) = &candidate.profile_crc32 {
                                            pill(ui, &format!("CRC {crc}"), GOOD);
                                        }
                                        match &ver_outcome_here {
                                            Some(CandidateVerificationOutcome::Verified(..)) if !ver_running_here => {
                                                pill(ui, "Archive verified", GOOD);
                                            }
                                            Some(CandidateVerificationOutcome::ArchiveFailed(_)) => {
                                                pill(ui, "Verification failed", BAD);
                                            }
                                            Some(CandidateVerificationOutcome::Unavailable(_)) if !ver_running_here => {
                                                pill(ui, "Verification unavailable", WARN);
                                            }
                                            _ => {}
                                        }

                                        if candidate.source == CandidateSource::WorldBackup {
                                            if !is_remote {
                                                if ver_running_here {
                                                    if ui.button("Cancel verification").clicked() {
                                                        self.cancel_verification();
                                                    }
                                                } else {
                                                    let verify_btn = ui.add_enabled(
                                                        !ver_running_any,
                                                        egui::Button::new("Verify archive"),
                                                    );
                                                    if verify_btn
                                                        .on_disabled_hover_text("Wait for the current archive verification to finish")
                                                        .on_hover_text(
                                                            "Runs a read-only full-archive integrity check without writing files or starting a restore",
                                                        )
                                                        .clicked()
                                                    {
                                                        action = Some(InvestigationAction::VerifyLocalArchive {
                                                            endpoint: candidate.endpoint.clone(),
                                                            map: candidate.map.clone(),
                                                            archive_path: candidate.archive_path.clone(),
                                                        });
                                                    }
                                                }
                                            } else {
                                                if ctx.can_review_host && !report.readiness.is_blocked() {
                                                    if let (Some(revision),Some(crc))=(&candidate.recovery_revision,&candidate.profile_crc32) {
                                                        if ui.button("Review recovery on host").clicked() {
                                                            action=Some(InvestigationAction::ReviewHost {
                                                                endpoint:candidate.endpoint.clone(), map:candidate.map.clone(),
                                                                archive:candidate.archive_path.to_string_lossy().into_owned(), entry:candidate.entry_name.clone(),
                                                                revision:revision.clone(), crc:crc.clone(),incident:self.incident_time_input.clone(),
                                                            });
                                                        }
                                                    } else {
                                                        ui.label(RichText::new("For guided recovery, stop the cluster, clear transfer blockers, test this ZIP in Backups and rescan within five minutes. You need recovery access on every affected map.").color(MUTED).size(scale::SMALL));
                                                    }
                                                }
                                                let download_why = if !ctx.can_verify_download {
                                                    ctx.backups_refusal.unwrap_or("Backup verification is unavailable for this host")
                                                } else {
                                                    ""
                                                };
                                                let btn = ui.add_enabled(
                                                    ctx.can_verify_download,
                                                    egui::Button::new("Verify downloaded copy"),
                                                );
                                                if btn
                                                    .on_disabled_hover_text(download_why)
                                                    .on_hover_text(
                                                        "Opens Backups -> Test a download to verify a downloaded copy offline on this computer",
                                                    )
                                                    .clicked()
                                                {
                                                    action = Some(InvestigationAction::OpenDownloadVerifier {
                                                        endpoint: candidate.endpoint.clone(),
                                                        map: candidate.map.clone(),
                                                    });
                                                }
                                            }
                                        }

                                        let player_tab = candidate.source == CandidateSource::PlayerBackup;
                                        let tab_refusal = if player_tab {
                                            ctx.player_backups_refusal
                                        } else {
                                            ctx.backups_refusal
                                        };
                                        let blocked = report.readiness.is_blocked() || tab_refusal.is_some() || ver_failed_here;
                                        let disabled_why = if ver_failed_here {
                                            "This archive failed verification"
                                        } else if report.readiness.is_blocked() {
                                            "Resolve the readiness blockers above before opening restore review"
                                        } else {
                                            tab_refusal.unwrap_or_default()
                                        };
                                        let btn = ui.add_enabled(!blocked, egui::Button::new("Open Backups to review"));
                                        if btn
                                            .on_disabled_hover_text(disabled_why)
                                            .on_hover_text("Opens the Backups page read-only so you can review and confirm restore")
                                            .clicked()
                                        {
                                            action = Some(InvestigationAction::OpenServerBackups {
                                                endpoint: candidate.endpoint.clone(),
                                                map: candidate.map.clone(),
                                                player_tab,
                                            });
                                        }
                                    });
                                    if ver_running_here {
                                        busy_line(ui, RichText::new("Running read-only archive verification...").color(MUTED));
                                    } else if let Some(outcome) = &ver_outcome_here {
                                        let (detail, colour) = match outcome {
                                            CandidateVerificationOutcome::Verified(detail, _) => (detail.as_str(), GOOD),
                                            CandidateVerificationOutcome::ArchiveFailed(detail) => (detail.as_str(), BAD),
                                            CandidateVerificationOutcome::Unavailable(detail) => (detail.as_str(), WARN),
                                        };
                                        ui.label(RichText::new(detail).size(scale::SMALL).color(colour));
                                        if let (false, false, Some(request), CandidateVerificationOutcome::Verified(_, Some(stamp))) =
                                            (is_remote, ver_running_any, &self.scanned, outcome)
                                        {
                                            if rescan.is_none() && self.recovery.review(ui, request, &report, candidate, stamp) {
                                                action = Some(InvestigationAction::ConfirmRecovery);
                                            }
                                        }
                                    }
                                    let archive_name = candidate
                                        .archive_path
                                        .file_name()
                                        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                                    ui.label(
                                        RichText::new(format!(
                                            "{}, {}, entry {} ({}), archive {} ({})",
                                            when_text(candidate.timestamp),
                                            candidate.elapsed_text,
                                            candidate.entry_name,
                                            format_size(candidate.entry_size),
                                            archive_name,
                                            format_size(candidate.archive_size)
                                        ))
                                        .size(scale::SMALL)
                                        .color(TEXT),
                                    );
                                    ui.label(
                                        RichText::new(format!("Why selected: {}", candidate.selection_reason))
                                            .size(scale::SMALL)
                                            .color(GOOD),
                                    );
                                    ui.label(
                                        RichText::new(&candidate.progress_note)
                                            .size(scale::SMALL)
                                            .color(MUTED),
                                    );
                                });
                            });
                            ui.add_space(4.0);
                        }
                    }
                });

                ui.add_space(6.0);

                // Uncertain leads (separate from verified candidates).
                if !report.uncertain_leads.is_empty() {
                    card(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            card_title(ui, &format!("Uncertain leads ({})", report.uncertain_leads.len()));
                            if chip(
                                ui,
                                self.show_uncertain,
                                if self.show_uncertain { "Hide leads" } else { "Show leads" },
                            ) {
                                self.show_uncertain = !self.show_uncertain;
                            }
                        });
                        ui.label(
                            RichText::new(
                                "These matches lack verified archive ownership, map match, completeness or exact .arkprofile identity and are never ranked as verified restore candidates.",
                            )
                            .size(scale::SMALL)
                            .color(MUTED),
                        );
                        if self.show_uncertain {
                            ui.add_space(4.0);
                            for lead in &report.uncertain_leads {
                                let name = lead
                                    .archive_path
                                    .file_name()
                                    .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                                ui.label(
                                    RichText::new(format!(
                                        "{} ({}) {}: {} in {name}: {}",
                                        lead.server_name,
                                        map_name(&lead.map),
                                        when_text(lead.timestamp),
                                        lead.entry_name,
                                        lead.reason
                                    ))
                                    .size(scale::SMALL)
                                    .color(WARN),
                                );
                            }
                        }
                    });
                    ui.add_space(6.0);
                }

                // Unified chronological timeline.
                card(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        card_title(ui, &format!("Timeline ({})", report.timeline.len()));
                        if chip(
                            ui,
                            self.show_timeline,
                            if self.show_timeline { "Hide timeline" } else { "Show timeline" },
                        ) {
                            self.show_timeline = !self.show_timeline;
                        }
                    });
                    if self.show_timeline {
                        if report.timeline.is_empty() {
                            ui.label(RichText::new("No timeline events recorded for this EOS ID.").color(MUTED));
                        } else {
                            ui.add_space(4.0);
                            for event in &report.timeline {
                                entry_row(ui, |ui| {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(RichText::new(&event.time_text).strong().color(TEXT));
                                        pill(
                                            ui,
                                            event.layer.label(),
                                            match event.layer {
                                                IdentityLayer::Account => LINK,
                                                IdentityLayer::Survivor => GOOD,
                                                IdentityLayer::TransferClue => WARN,
                                            },
                                        );
                                        ui.label(RichText::new(&event.server_name).color(MUTED));
                                    });
                                    ui.label(RichText::new(&event.summary).size(scale::SMALL).color(TEXT));
                                    ui.label(RichText::new(&event.detail).size(scale::SMALL).color(MUTED));
                                });
                                ui.add_space(4.0);
                            }
                        }
                    }
                });
            });

        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::own_dir;
    use chrono::TimeZone;

    pub(super) const EOS_ID: &str = "000e11a3b2c4d5e6f708192a3b4c5d6e";
    pub(super) const OTHER_ID: &str = "111e11a3b2c4d5e6f708192a3b4c5d6e";

    pub(super) fn make_server(root: &Path, endpoint: &str, name: &str, map: &str, cluster: &str) -> Server {
        Server {
            endpoint: endpoint.into(),
            name: name.into(),
            map: map.into(),
            cluster_id: cluster.into(),
            cluster_dir: root.join("cluster-shared").to_string_lossy().into_owned(),
            folder: root.join(endpoint).to_string_lossy().into_owned(),
            ..Server::default()
        }
    }

    pub(super) fn write_zip(path: &Path, owner: Option<&str>, entries: &[(&str, &[u8])]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let comment = owner.map(|ep| format!("ArkServerHub backup v1 owner={ep}"));
        backup::zip_of(path, entries.iter().copied(), comment, zip::write::SimpleFileOptions::default());
    }

    #[test]
    fn destination_picks_active_cluster_and_unscanned_claims_keep_untagged_backups_uncertain() {
        let root = own_dir("o10-unscanned-owner");
        let mut dest = make_server(&root, "dest", "Destination", "TheIsland_WP", "alpha");
        let mut outside = make_server(&root, "outside", "Outside", "Ragnarok_WP", "beta");
        for server in [&mut dest, &mut outside] {
            server.backup_dir = root.join("shared").to_string_lossy().into_owned();
            server.extra_args = "?AltSaveDirectoryName=Transfer".into();
        }
        assert_eq!(dest.backups_dir(), outside.backups_dir());
        let sibling = make_server(&root, "sibling", "Sibling", "Aberration_WP", "beta");
        let live = Live {
            state: State::Running,
            run_binds: Some(launch::effective(&dest)),
            ..Live::default()
        };
        let mut profiles = vec![
            ProfileTarget::capture(&dest, None, EOS_ID),
            ProfileTarget::capture(&outside, None, EOS_ID),
            ProfileTarget::capture(&sibling, Some(&live), EOS_ID),
        ];
        retain_transfer_cluster(&mut profiles, None, Some("dest"), Some("outside"));
        assert_eq!(
            profiles.iter().map(|p| p.endpoint.as_str()).collect::<Vec<_>>(),
            ["dest", "sibling"]
        );
        let at = Local.with_ymd_and_hms(2026, 11, 24, 14, 0, 0).unwrap();
        let zip = dest
            .backups_dir()
            .join(PLAYER_FOLDER)
            .join(backup::player_zip_name("disconnect", at, "Rex", EOS_ID));
        write_zip(&zip, None, &[(&format!("{EOS_ID}.arkprofile"), b"player")]);
        let request = InvestigationRequest {
            eos_id: EOS_ID.into(),
            known_names: vec![],
            source_endpoint: None,
            destination_endpoint: Some("dest".into()),
            incident_time: None,
            profiles,
            backup_claims: backup_claims(&[dest, outside, sibling], &[]),
            requested_at: Local::now(),
        };
        let report = run_investigation(&request, &AtomicBool::new(false), |_, _, _| {});
        assert!(report.candidates.is_empty());
        assert_eq!(report.uncertain_leads.len(), 1);
        assert!(report.uncertain_leads[0].reason.contains("ownership is uncertain"));
        assert!(!plain_summary(&report).contains("Outside"));
    }

    #[test]
    fn readiness_requires_complete_evidence_and_all_candidate_servers_stopped() {
        let root = own_dir("o10-readiness");
        let island = make_server(&root, "island", "Island", "TheIsland_WP", "");
        let rag = make_server(&root, "rag", "Ragnarok", "Ragnarok_WP", "");
        fs::create_dir_all(island.saves_dir()).unwrap();
        fs::create_dir_all(rag.saves_dir()).unwrap();
        let zip = island.backups_dir().join("TheIsland_WP_24.11.2026_14.00.00.zip");
        write_zip(
            &zip,
            Some("island"),
            &[("TheIsland_WP.ark", b"world"), (&format!("{EOS_ID}.arkprofile"), b"player")],
        );
        let mut request = InvestigationRequest {
            eos_id: EOS_ID.into(),
            known_names: vec![],
            source_endpoint: None,
            destination_endpoint: None,
            incident_time: None,
            profiles: vec![
                ProfileTarget::capture(&island, None, EOS_ID),
                ProfileTarget::capture(&rag, None, EOS_ID),
            ],
            backup_claims: backup_claims(&[island.clone(), rag], &[]),
            requested_at: Local::now(),
        };
        let scan = |req: &InvestigationRequest| run_investigation(req, &AtomicBool::new(false), |_, _, _| {});
        let mut report = scan(&request);
        assert_eq!(report.candidates.len(), 1);
        assert!(!report.readiness.is_blocked(), "{:?}", report.readiness.blockers);
        let saves = request.profiles[1].active_saves.take();
        let unknown = scan(&request);
        assert!(unknown.truncated && unknown.readiness.is_blocked());
        request.profiles[1].active_saves = saves;
        request.profiles[1].active_cluster_dir = Some(root.join("missing-base/clusters/alpha"));
        let missing = scan(&request);
        assert!(missing.truncated && missing.readiness.is_blocked());
        fs::create_dir(root.join("missing-base")).unwrap();
        assert!(!scan(&request).readiness.is_blocked());
        request.profiles[1].active_cluster_dir = None;
        report.truncated = true;
        assert!(assess_readiness(&report, &request).is_blocked());
        report.truncated = false;
        request.profiles[1].live_state = State::Busy;
        assert!(assess_readiness(&report, &request).is_blocked());
        request.profiles[1].live_state = State::Running;
        request.profiles[1].online_now = true;
        assert!(assess_readiness(&report, &request).is_blocked());
        request.profiles[1].online_now = false;
        let mut second = report.candidates[0].clone();
        second.endpoint = "rag".into();
        report.candidates.push(second);
        for state in [State::Running, State::Updating, State::Installing] {
            request.profiles[1].live_state = state;
            assert!(assess_readiness(&report, &request).is_blocked(), "{state:?}");
        }
        request.profiles[1].live_state = State::Stopped;
        fs::write(island.saves_dir().join("TheIsland_WP.ark-journal"), b"pending").unwrap();
        let journal = scan(&request);
        assert!(journal.live_profiles.is_empty());
        assert!(journal.readiness.blockers.iter().any(|b| b.title == "Save journal present"));
    }

    #[test]
    fn investigates_real_saves_cluster_player_and_world_backups_read_only() {
        let root = own_dir("o10-read-only-investigation");
        let mut island = make_server(&root, "island", "Island Main", "TheIsland_WP", "alpha");
        let rag = make_server(&root, "rag", "Ragnarok", "Ragnarok_WP", "alpha");
        island.history = Arc::new(vec![HistoryEntry {
            name: "Rex".into(),
            profile: "TekSurvivor".into(),
            id: EOS_ID.into(),
            first_seen: "2026-11-20 10:00".into(),
            last_seen: "2026-11-24 14:15".into(),
            sessions: 7,
        }]);

        // Live save file on Island only (none on Ragnarok).
        let island_saves = island.saves_dir();
        fs::create_dir_all(&island_saves).unwrap();
        let live_profile = island_saves.join(format!("{EOS_ID}.arkprofile"));
        fs::write(&live_profile, b"live-profile-bytes").unwrap();
        let live_tribe = island_saves.join("12345.arktribe");
        fs::write(&live_tribe, b"tribe-bytes").unwrap();

        // Cluster transfer clue file.
        let cluster_dir = root.join("cluster-shared").join("clusters").join("alpha");
        fs::create_dir_all(&cluster_dir).unwrap();
        let transfer_blob = cluster_dir.join(EOS_ID);
        fs::write(&transfer_blob, b"transfer-clue").unwrap();

        // Verified per-player backup on Island.
        let player_zip_dir = island.backups_dir().join(PLAYER_FOLDER);
        let at_before = Local.with_ymd_and_hms(2026, 11, 24, 14, 10, 0).unwrap();
        let player_zip = player_zip_dir.join(backup::player_zip_name("disconnect", at_before, "Rex", EOS_ID));
        write_zip(&player_zip, None, &[(&format!("{EOS_ID}.arkprofile"), b"player-zip-data")]);

        // Verified world backup on Island (exact owner + exact map + exact .arkprofile).
        let world_zip = island.backups_dir().join("TheIsland_WP_24.11.2026_14.00.00.zip");
        write_zip(
            &world_zip,
            Some("island"),
            &[
                ("TheIsland_WP.ark", b"world"),
                (&format!("{EOS_ID}.arkprofile"), b"world-profile-data"),
                ("999.arktribe", b"tribe"),
            ],
        );

        // Foreign-owner world backup on Island -> must be uncertain lead, NOT verified candidate.
        let foreign_zip = island.backups_dir().join("TheIsland_WP_24.11.2026_14.20.00.zip");
        write_zip(
            &foreign_zip,
            Some("someone-else"),
            &[("TheIsland_WP.ark", b"world"), (&format!("{EOS_ID}.arkprofile"), b"foreign-data")],
        );

        // Unreadable/corrupt archive -> counted in unreadable_archives.
        let bad_zip = island.backups_dir().join("TheIsland_WP_24.11.2026_14.25.00.zip");
        fs::write(&bad_zip, b"not a valid zip").unwrap();

        // Substring-only file for another player on Ragnarok -> never matched as EOS_ID.
        let rag_zip = rag.backups_dir().join("Ragnarok_WP_24.11.2026_14.05.00.zip");
        write_zip(
            &rag_zip,
            Some("rag"),
            &[("Ragnarok_WP.ark", b"world"), (&format!("{OTHER_ID}.arkprofile"), b"other")],
        );

        let incident = parse_incident_time("2026-11-24 14:15").unwrap();
        let request = InvestigationRequest {
            eos_id: EOS_ID.into(),
            known_names: vec!["Rex".into()],
            source_endpoint: Some("island".into()),
            destination_endpoint: Some("rag".into()),
            incident_time: incident,
            profiles: vec![
                ProfileTarget::capture(&island, None, EOS_ID),
                ProfileTarget::capture(&rag, None, EOS_ID),
            ],
            backup_claims: backup_claims(&[island.clone(), rag.clone()], &[]),
            requested_at: Local.with_ymd_and_hms(2026, 11, 24, 15, 0, 0).unwrap(),
        };

        let cancel = AtomicBool::new(false);
        let report = run_investigation(&request, &cancel, |_, _, _| {});

        assert!(!report.cancelled);
        assert_eq!(report.profiles_checked, 2);
        assert_eq!(report.cluster_roots_checked, 1, "shared cluster folder is deduplicated");
        assert_eq!(report.live_profiles.len(), 1);
        assert_eq!(report.transfer_clues.len(), 1);
        assert_eq!(report.candidates.len(), 2, "only exact owned/player backups are verified");
        assert_eq!(report.uncertain_leads.len(), 1, "foreign-owner backup stays uncertain");
        assert_eq!(report.unreadable_archives, 1);
        assert_eq!(report.tribe_files_seen, 2);

        // Top candidate is the closest pre-incident verified backup (14:10 player backup before 14:00 world backup).
        assert_eq!(report.candidates[0].source, CandidateSource::PlayerBackup);
        assert!(report.candidates[0].selection_reason.contains("predates incident time"));

        // Readiness must be blocked because of the transfer clue and unreadable archive.
        assert!(report.readiness.is_blocked());
        assert!(report.readiness.blockers.iter().any(|b| b.title == "Possible in-flight transfer"));
        assert!(report
            .readiness
            .blockers
            .iter()
            .any(|b| b.title == "Incomplete or unreadable sources"));

        // Read-only invariant: every file on disk is untouched.
        assert_eq!(fs::read(&live_profile).unwrap(), b"live-profile-bytes");
        assert_eq!(fs::read(&transfer_blob).unwrap(), b"transfer-clue");
    }

    #[test]
    fn ranking_prefers_expected_source_and_pre_incident_backups_then_recency() {
        let now = Local.with_ymd_and_hms(2026, 11, 24, 16, 0, 0).unwrap();
        let incident = NaiveDateTime::parse_from_str("2026-11-24 14:00", "%Y-%m-%d %H:%M").unwrap();
        let make = |ep: &str, rel: MapRelevance, h: u32, m: u32| BackupCandidate {
            endpoint: ep.into(),
            server_name: ep.into(),
            map: "TheIsland_WP".into(),
            cluster_id: "c1".into(),
            source: CandidateSource::WorldBackup,
            archive_path: PathBuf::from(format!("{ep}_{h}_{m}.zip")),
            entry_name: format!("{EOS_ID}.arkprofile"),
            entry_size: 1024,
            archive_size: 4096,
            archive_stamp: None,
            recovery_revision: None,
            profile_crc32: None,
            timestamp: Some(Local.with_ymd_and_hms(2026, 11, 24, h, m, 0).unwrap()),
            manual: false,
            relevance: rel,
            selection_reason: String::new(),
            elapsed_text: String::new(),
            progress_note: String::new(),
        };

        let mut list = vec![
            make("dest", MapRelevance::ExpectedDestination, 13, 55),
            make("src", MapRelevance::ExpectedSource, 14, 10), // after incident
            make("src", MapRelevance::ExpectedSource, 13, 30), // 30m before incident
            make("src", MapRelevance::ExpectedSource, 13, 50), // 10m before incident (best!)
        ];
        rank_candidates(&mut list, Some("src"), Some("dest"), Some(incident), now);
        let order: Vec<String> = list.iter().map(|c| c.archive_path.to_string_lossy().into_owned()).collect();
        assert_eq!(order, vec!["src_13_50.zip", "src_13_30.zip", "src_14_10.zip", "dest_13_55.zip"]);
    }

    #[test]
    fn conflicting_live_copies_and_running_servers_block_restore_review() {
        let root = own_dir("o10-blockers");
        let island = make_server(&root, "island", "Island", "TheIsland_WP", "alpha");
        let rag = make_server(&root, "rag", "Ragnarok", "Ragnarok_WP", "alpha");
        for srv in [&island, &rag] {
            let saves = srv.saves_dir();
            fs::create_dir_all(&saves).unwrap();
            fs::write(saves.join(format!("{EOS_ID}.arkprofile")), b"copy").unwrap();
        }
        let zip = island.backups_dir().join("TheIsland_WP_24.11.2026_14.00.00.zip");
        write_zip(
            &zip,
            Some("island"),
            &[("TheIsland_WP.ark", b"w"), (&format!("{EOS_ID}.arkprofile"), b"p")],
        );

        let running = Live {
            state: State::Running,
            ..Live::default()
        };
        let request = InvestigationRequest {
            eos_id: EOS_ID.into(),
            known_names: Vec::new(),
            source_endpoint: Some("island".into()),
            destination_endpoint: Some("rag".into()),
            incident_time: None,
            profiles: vec![
                ProfileTarget::capture(&island, Some(&running), EOS_ID),
                ProfileTarget::capture(&rag, None, EOS_ID),
            ],
            backup_claims: backup_claims(&[island.clone(), rag.clone()], &[]),
            requested_at: Local::now(),
        };
        let report = run_investigation(&request, &AtomicBool::new(false), |_, _, _| {});
        assert!(report
            .readiness
            .blockers
            .iter()
            .any(|b| b.title == "Relevant servers are still running"));
        // Even if stopped, two live copies on two maps block review.
        let stopped_req = InvestigationRequest {
            profiles: vec![
                ProfileTarget::capture(&island, None, EOS_ID),
                ProfileTarget::capture(&rag, None, EOS_ID),
            ],
            ..request
        };
        let stopped_report = run_investigation(&stopped_req, &AtomicBool::new(false), |_, _, _| {});
        assert!(stopped_report
            .readiness
            .blockers
            .iter()
            .any(|b| b.title == "Conflicting live survivor copies"));
    }

    #[test]
    fn cancellation_stops_investigation_early_and_marks_report_cancelled() {
        let root = own_dir("o10-cancel");
        let island = make_server(&root, "island", "Island", "TheIsland_WP", "");
        let request = InvestigationRequest {
            eos_id: EOS_ID.into(),
            known_names: Vec::new(),
            source_endpoint: Some("island".into()),
            destination_endpoint: None,
            incident_time: None,
            profiles: vec![ProfileTarget::capture(&island, None, EOS_ID)],
            backup_claims: backup_claims(std::slice::from_ref(&island), &[]),
            requested_at: Local::now(),
        };
        let cancel = AtomicBool::new(true);
        let report = run_investigation(&request, &cancel, |_, _, _| {});
        assert!(report.cancelled);
        assert_eq!(report.archives_inspected, 0);
    }

    #[test]
    fn incident_time_parser_validates_format() {
        assert_eq!(parse_incident_time("  ").unwrap(), None);
        assert!(parse_incident_time("2026-11-24 14:30").unwrap().is_some());
        assert!(parse_incident_time("not-a-date").is_err());
    }

    #[test]
    fn oversized_names_and_excess_archive_leads_never_produce_a_complete_scan() {
        let root = own_dir("o10-archive-limits");
        let profile = format!("{EOS_ID}.arkprofile");
        let backup_name = format!("{EOS_ID}.profilebak");
        let stop = AtomicBool::new(false);
        let inspect = |path: &Path| inspect_zip_profile(path, &profile, &backup_name, EOS_ID, &stop);
        let too_long = root.join("long.zip");
        write_zip(&too_long, None, &[(&"a".repeat(1025), b"name")]);
        assert!(matches!(inspect(&too_long), Err(err) if err.kind() == io::ErrorKind::InvalidData));

        let many = root.join("many.zip");
        let names: Vec<_> = (0..=MAX_LEADS_PER_ARCHIVE).map(|i| format!("{i}/{profile}")).collect();
        let entries: Vec<_> = names.iter().map(|n| (n.as_str(), b"data".as_slice())).collect();
        write_zip(&many, None, &entries);
        let inspected = inspect(&many).unwrap();
        assert_eq!(inspected.other_leads.len(), MAX_LEADS_PER_ARCHIVE);
        assert!(inspected.truncated);
    }

    #[test]
    fn corrupt_crc_duplicate_names_symlinks_and_bounds_stay_uncertain_never_verified() {
        let root = own_dir("o10-local-crc-dups");
        let island = make_server(&root, "island", "Island Main", "TheIsland_WP", "alpha");
        let backups = island.backups_dir();
        fs::create_dir_all(&backups).unwrap();

        let profile_lower = format!("{EOS_ID}.arkprofile");
        let profile_upper = format!("{}.arkprofile", EOS_ID.to_ascii_uppercase());
        let stored = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);

        // 1. Valid world backup -> CRC-verified candidate.
        let valid_bytes = b"good-local-survivor-profile";
        let expected_crc = format!("{:08x}", crc32fast::hash(valid_bytes));
        let valid_zip = backups.join("TheIsland_WP_24.11.2026_14.00.00.zip");
        backup::zip_of(
            &valid_zip,
            [
                ("TheIsland_WP.ark", b"world".as_slice()),
                (profile_lower.as_str(), valid_bytes.as_slice()),
            ],
            Some("ArkServerHub backup v1 owner=island".into()),
            stored,
        );

        // 2. Corrupted payload CRC.
        let corrupt_zip = backups.join("TheIsland_WP_24.11.2026_14.01.00.zip");
        let bad_payload = b"corrupt-local-profile-bytes";
        backup::zip_of(
            &corrupt_zip,
            [
                ("TheIsland_WP.ark", b"world".as_slice()),
                (profile_lower.as_str(), bad_payload.as_slice()),
            ],
            Some("ArkServerHub backup v1 owner=island".into()),
            stored,
        );
        let mut raw = fs::read(&corrupt_zip).unwrap();
        let pos = raw.windows(bad_payload.len()).position(|w| w == bad_payload).unwrap();
        raw[pos] ^= 1;
        fs::write(&corrupt_zip, raw).unwrap();

        // 3. Exact duplicate entry names.
        let exact_dup_zip = backups.join("TheIsland_WP_24.11.2026_14.02.00.zip");
        backup::duplicate_profile_zip(&exact_dup_zip, &profile_lower);

        // 4. Case-colliding duplicate entry names.
        let case_dup_zip = backups.join("TheIsland_WP_24.11.2026_14.03.00.zip");
        backup::zip_of(
            &case_dup_zip,
            [
                ("TheIsland_WP.ark", b"world".as_slice()),
                (profile_lower.as_str(), b"lower".as_slice()),
                (profile_upper.as_str(), b"upper".as_slice()),
            ],
            Some("ArkServerHub backup v1 owner=island".into()),
            stored,
        );

        // 5. Symlink entry named <eos_id>.arkprofile inside ZIP.
        let symlink_zip = backups.join("TheIsland_WP_24.11.2026_14.04.00.zip");
        {
            use std::io::Write;
            let mut writer = zip::ZipWriter::new(File::create(&symlink_zip).unwrap());
            writer.set_comment("ArkServerHub backup v1 owner=island".to_string()).unwrap();
            writer.start_file("TheIsland_WP.ark", stored).unwrap();
            writer.write_all(b"world").unwrap();
            writer.add_symlink(&profile_lower, "../outside", stored).unwrap();
            writer.finish().unwrap();
        }

        let request = InvestigationRequest {
            eos_id: EOS_ID.into(),
            known_names: Vec::new(),
            source_endpoint: Some("island".into()),
            destination_endpoint: None,
            incident_time: None,
            profiles: vec![ProfileTarget::capture(&island, None, EOS_ID)],
            backup_claims: backup_claims(std::slice::from_ref(&island), &[]),
            requested_at: Local::now(),
        };
        let report = run_investigation(&request, &AtomicBool::new(false), |_, _, _| {});
        assert_eq!(report.candidates.len(), 1, "only CRC-verified non-duplicate archive passes");
        assert_eq!(report.candidates[0].profile_crc32.as_deref(), Some(expected_crc.as_str()));
        assert_eq!(report.unreadable_archives, 4, "corrupt CRC + exact dup + case dup + symlink");
        assert!(report.truncated);
        assert_eq!(report.uncertain_leads.len(), 4);
        assert!(report.readiness.is_blocked());

        // Bounded byte cap rejects oversized profile without verifying.
        let oversized_zip = root.join("oversized.zip");
        backup::zip_of(
            &oversized_zip,
            [(profile_lower.as_str(), vec![b'Z'; 4096])],
            Some("ArkServerHub backup v1 owner=island".into()),
            stored,
        );
        let bounded = inspect_zip_profile_with_bounds(
            &oversized_zip,
            &profile_lower,
            &format!("{EOS_ID}.profilebak"),
            EOS_ID,
            1024,
            1024 * 1024,
            1_000,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(bounded.truncated);
        assert!(bounded.archive_unreadable);
        assert!(matches!(
            bounded.profile,
            ExactProfileStatus::Unverified { ref reason, .. } if reason.contains("bounded verification limit")
        ));
    }

    #[test]
    fn cancelled_scan_blocks_readiness_and_o4_verification_runs_read_only() {
        let root = own_dir("o10-local-o4-handoff");
        let island = make_server(&root, "island", "Island", "TheIsland_WP", "alpha");
        let backups = island.backups_dir();
        fs::create_dir_all(&backups).unwrap();
        let archive = backups.join("TheIsland_WP_24.11.2026_14.00.00.zip");
        write_zip(
            &archive,
            Some("island"),
            &[
                ("TheIsland_WP.ark", b"world-data"),
                (&format!("{EOS_ID}.arkprofile"), b"profile-data"),
            ],
        );

        // Cancelled investigation must block readiness.
        let request = InvestigationRequest {
            eos_id: EOS_ID.into(),
            known_names: Vec::new(),
            source_endpoint: Some("island".into()),
            destination_endpoint: None,
            incident_time: None,
            profiles: vec![ProfileTarget::capture(&island, None, EOS_ID)],
            backup_claims: backup_claims(std::slice::from_ref(&island), &[]),
            requested_at: Local::now(),
        };
        let cancelled = run_investigation(&request, &AtomicBool::new(true), |_, _, _| {});
        assert!(cancelled.cancelled);
        assert!(cancelled.readiness.is_blocked());
        assert!(cancelled
            .readiness
            .blockers
            .iter()
            .any(|b| b.title == "Incomplete or unreadable sources"));

        // Local O4 archive verification handoff succeeds for matching owner/map and leaves disk untouched.
        let mut state = InvestigationState::default();
        let ok_key = CandidateVerificationKey {
            archive_path: archive.clone(),
            endpoint: "island".into(),
            map: "TheIsland_WP".into(),
        };
        state.start_candidate_verification(archive.clone(), "island".into(), "TheIsland_WP".into());
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while state.verification.is_some() && std::time::Instant::now() < deadline {
            state.poll();
            std::thread::sleep(Duration::from_millis(10));
        }
        match state.verification_outcomes.get(&ok_key) {
            Some(CandidateVerificationOutcome::Verified(detail, _)) => {
                assert!(detail.contains("Archive verified"), "{detail}");
            }
            other => panic!("expected matching archive to verify, got {other:?}"),
        }
        assert_eq!(fs::read_dir(&backups).unwrap().count(), 1, "zero files written during O4 check");

        // Owner mismatch fails O4 verification cleanly.
        let wrong_key = CandidateVerificationKey {
            archive_path: archive.clone(),
            endpoint: "wrong-owner".into(),
            map: "TheIsland_WP".into(),
        };
        state.start_candidate_verification(archive, "wrong-owner".into(), "TheIsland_WP".into());
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while state.verification.is_some() && std::time::Instant::now() < deadline {
            state.poll();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            matches!(
                state.verification_outcomes.get(&wrong_key),
                Some(CandidateVerificationOutcome::ArchiveFailed(_))
            ),
            "wrong owner must record ArchiveFailed: {:?}",
            state.verification_outcomes.get(&wrong_key)
        );
    }

    #[test]
    fn o4_verification_preserves_failure_across_candidates_and_distinguishes_unc_start_error() {
        let root = own_dir("o10-o4-per-candidate-unc");
        let island = make_server(&root, "island", "Island", "TheIsland_WP", "alpha");
        let backups = island.backups_dir();
        fs::create_dir_all(&backups).unwrap();
        let bad_archive = backups.join("TheIsland_WP_24.11.2026_14.00.00.zip");
        let good_archive = backups.join("TheIsland_WP_24.11.2026_14.10.00.zip");
        write_zip(
            &bad_archive,
            Some("other-server"),
            &[
                ("TheIsland_WP.ark", b"world-data"),
                (&format!("{EOS_ID}.arkprofile"), b"profile-data"),
            ],
        );
        write_zip(
            &good_archive,
            Some("island"),
            &[
                ("TheIsland_WP.ark", b"world-data"),
                (&format!("{EOS_ID}.arkprofile"), b"profile-data"),
            ],
        );

        let wait_ver = |state: &mut InvestigationState| {
            let deadline = std::time::Instant::now() + Duration::from_secs(15);
            while state.verification.is_some() && std::time::Instant::now() < deadline {
                state.poll();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(state.verification.is_none(), "verification timed out");
        };

        let mut state = InvestigationState::default();
        let bad_key = CandidateVerificationKey {
            archive_path: bad_archive.clone(),
            endpoint: "island".into(),
            map: "TheIsland_WP".into(),
        };
        let good_key = CandidateVerificationKey {
            archive_path: good_archive.clone(),
            endpoint: "island".into(),
            map: "TheIsland_WP".into(),
        };

        // 1. Candidate A fails O4 verification (wrong owner).
        state.start_candidate_verification(bad_archive, "island".into(), "TheIsland_WP".into());
        wait_ver(&mut state);
        assert!(matches!(
            state.verification_outcomes.get(&bad_key),
            Some(CandidateVerificationOutcome::ArchiveFailed(_))
        ));

        // 2. Verifying Candidate B succeeds AND preserves Candidate A's ArchiveFailed state.
        state.start_candidate_verification(good_archive, "island".into(), "TheIsland_WP".into());
        wait_ver(&mut state);
        assert!(matches!(
            state.verification_outcomes.get(&good_key),
            Some(CandidateVerificationOutcome::Verified(..))
        ));
        assert!(
            matches!(
                state.verification_outcomes.get(&bad_key),
                Some(CandidateVerificationOutcome::ArchiveFailed(_))
            ),
            "verifying another archive must not clear an earlier candidate's O4 failure"
        );

        // 3. Attempting O4 verification on a UNC path records Unavailable (not ArchiveFailed)
        // and leaves both earlier candidates' outcomes intact.
        let unc_path = PathBuf::from(r"\\fileserver\ark-backups\TheIsland_WP_24.11.2026_14.20.00.zip");
        let unc_key = CandidateVerificationKey {
            archive_path: unc_path.clone(),
            endpoint: "island".into(),
            map: "TheIsland_WP".into(),
        };
        state.start_candidate_verification(unc_path, "island".into(), "TheIsland_WP".into());
        assert!(state.verification.is_none(), "UNC start rejection spawns no worker");
        match state.verification_outcomes.get(&unc_key) {
            Some(CandidateVerificationOutcome::Unavailable(detail)) => {
                assert!(detail.contains("network/UNC"), "expected UNC start notice: {detail}");
            }
            other => panic!("expected Unavailable for UNC archive, got {other:?}"),
        }
        assert!(matches!(
            state.verification_outcomes.get(&bad_key),
            Some(CandidateVerificationOutcome::ArchiveFailed(_))
        ));
        assert!(matches!(
            state.verification_outcomes.get(&good_key),
            Some(CandidateVerificationOutcome::Verified(..))
        ));
    }

    #[test]
    fn investigation_state_invalidates_report_on_new_scan_cancel_and_changed_inputs() {
        let root = own_dir("o10-ui-invalidation");
        let island = make_server(&root, "island", "Island", "TheIsland_WP", "alpha");
        let make_report = |remote_host: Option<&str>| InvestigationReport {
            remote_host: remote_host.map(str::to_owned),
            eos_id: EOS_ID.into(),
            account_names: vec!["Rex".into()],
            survivor_names: Vec::new(),
            scanned_at: Local::now(),
            cancelled: false,
            timed_out: false,
            profiles_checked: 1,
            save_roots_checked: 1,
            cluster_roots_checked: 0,
            backup_roots_checked: 1,
            archives_inspected: 0,
            unreadable_archives: 0,
            truncated: false,
            tribe_files_seen: 0,
            live_profiles: Vec::new(),
            transfer_clues: Vec::new(),
            candidates: Vec::new(),
            uncertain_leads: Vec::new(),
            timeline: Vec::new(),
            issues: Vec::new(),
            readiness: RecoveryReadiness { blockers: Vec::new() },
        };

        let ctx = egui::Context::default();
        let profiles = vec![
            ("island".to_string(), "Island".to_string(), "TheIsland_WP".to_string()),
            ("rag".to_string(), "Ragnarok".to_string(), "Ragnarok_WP".to_string()),
        ];

        // 1. Starting a new local worker immediately invalidates any prior report and verification outcomes.
        let mut state = InvestigationState::default();
        state.eos_id_input = EOS_ID.into();
        state.source_endpoint = Some("island".into());
        state.report = Some(make_report(None));
        state.report_inputs = Some(state.current_inputs());
        state.verification_outcomes.insert(
            CandidateVerificationKey {
                archive_path: PathBuf::from("old.zip"),
                endpoint: "island".into(),
                map: "TheIsland_WP".into(),
            },
            CandidateVerificationOutcome::ArchiveFailed("old failure".into()),
        );
        let request = InvestigationRequest {
            eos_id: EOS_ID.into(),
            known_names: Vec::new(),
            source_endpoint: Some("island".into()),
            destination_endpoint: None,
            incident_time: None,
            profiles: vec![ProfileTarget::capture(&island, None, EOS_ID)],
            backup_claims: backup_claims(std::slice::from_ref(&island), &[]),
            requested_at: Local::now(),
        };
        state.start_worker(request, &ctx);
        assert!(state.report.is_none(), "starting a new local scan must clear the prior report");
        assert!(
            state.verification_outcomes.is_empty(),
            "new scan clears prior verification outcomes"
        );

        // 2. Cancelling in flight clears any pending job and prior report.
        state.report = Some(make_report(None));
        state.cancel_in_flight();
        assert!(state.pending.is_none());
        assert!(state.report.is_none(), "cancel must invalidate the report");

        // 3. Changing any form input invalidates a displayed local report.
        for mutate in [
            (|s: &mut InvestigationState| s.eos_id_input = OTHER_ID.into()) as fn(&mut InvestigationState),
            |s| s.source_endpoint = Some("rag".into()),
            |s| s.destination_endpoint = Some("rag".into()),
            |s| s.incident_time_input = "2026-11-24 14:30".into(),
            |s| s.scope = InvestigationScope::AllLocalServers,
        ] {
            state.eos_id_input = EOS_ID.into();
            state.source_endpoint = Some("island".into());
            state.destination_endpoint = None;
            state.incident_time_input.clear();
            state.scope = InvestigationScope::ClusterOrAll;
            state.report = Some(make_report(None));
            state.report_inputs = Some(state.current_inputs());
            mutate(&mut state);
            assert!(state.invalidate_if_inputs_changed());
            assert!(state.report.is_none(), "changing input must invalidate prior report");
        }

        // 4. Remote UI context: busy/error invalidates prior remote report, and changing inputs
        // while a remote scan is busy emits CancelScan.
        let run_frame = |state: &mut InvestigationState, ui_ctx: &InvestigationUiContext<'_>| -> Option<InvestigationAction> {
            let mut emitted = None;
            let _ = crate::ui::tests::draw_headless(&ctx, crate::ui::tests::TALL, Vec::new(), &mut |ui| {
                emitted = state.show_with_context(ui, &profiles, ui_ctx);
            });
            emitted
        };

        state.eos_id_input = EOS_ID.into();
        state.source_endpoint = Some("island".into());
        state.destination_endpoint = None;
        state.incident_time_input.clear();
        state.scope = InvestigationScope::ClusterOrAll;
        state.report = Some(make_report(Some("Box")));
        state.report_inputs = None;
        let _ = run_frame(
            &mut state,
            &InvestigationUiContext {
                remote_host: Some("Box"),
                ..InvestigationUiContext::default()
            },
        );
        assert!(
            state.report.is_some(),
            "matching remote report stays visible while inputs are unchanged"
        );

        // Changing scope invalidates the displayed remote report on the next frame.
        state.scope = InvestigationScope::AllLocalServers;
        let _ = run_frame(
            &mut state,
            &InvestigationUiContext {
                remote_host: Some("Box"),
                ..InvestigationUiContext::default()
            },
        );
        assert!(state.report.is_none(), "changed input must invalidate displayed remote report");

        // Remote busy clears any prior report and anchors inputs; changing input while busy requests CancelScan.
        state.report = Some(make_report(Some("Box")));
        state.report_inputs = Some(state.current_inputs());
        let busy_ctx = InvestigationUiContext {
            remote_host: Some("Box"),
            remote_busy: Some("Investigating on Box..."),
            ..InvestigationUiContext::default()
        };
        let _ = run_frame(&mut state, &busy_ctx);
        assert!(state.report.is_none(), "in-flight remote scan must clear prior report");

        state.eos_id_input = OTHER_ID.into();
        let act = run_frame(&mut state, &busy_ctx);
        assert!(
            matches!(act, Some(InvestigationAction::CancelScan)),
            "changing input while remote scan is busy must emit CancelScan"
        );

        // Remote error also clears any prior report.
        state.eos_id_input = EOS_ID.into();
        state.report = Some(make_report(Some("Box")));
        state.report_inputs = Some(state.current_inputs());
        let _ = run_frame(
            &mut state,
            &InvestigationUiContext {
                remote_host: Some("Box"),
                remote_error: Some("Timed out waiting for survivor investigation from Box."),
                ..InvestigationUiContext::default()
            },
        );
        assert!(state.report.is_none(), "remote error must invalidate prior report");
    }

    #[test]
    fn missing_ancestors_and_unreadable_siblings_block_desktop_readiness_while_preserving_absent_leaves() {
        let root = own_dir("desktop-r5-ancestors-siblings");
        let cluster = root.join("cluster-shared");
        let island_backup_base = root.join("island-backups");
        let rag_backup_base = root.join("rag-backups");
        let mut island = make_server(&root, "island", "Island", "TheIsland_WP", "alpha");
        let mut rag = make_server(&root, "rag", "Ragnarok", "Ragnarok_WP", "alpha");
        island.backup_dir = island_backup_base.to_string_lossy().into_owned();
        rag.backup_dir = rag_backup_base.to_string_lossy().into_owned();

        for dir in [
            Path::new(&island.folder),
            Path::new(&rag.folder),
            cluster.as_path(),
            island_backup_base.as_path(),
            rag_backup_base.as_path(),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        let island_backups = island.backups_dir();
        write_zip(
            &island_backups.join("TheIsland_WP_24.11.2026_14.00.00.zip"),
            Some("island"),
            &[("TheIsland_WP.ark", b"world"), (&format!("{EOS_ID}.arkprofile"), b"profile")],
        );

        let scan_servers = |servers: &[Server]| -> InvestigationReport {
            let request = InvestigationRequest {
                eos_id: EOS_ID.into(),
                known_names: Vec::new(),
                source_endpoint: Some("island".into()),
                destination_endpoint: Some("rag".into()),
                incident_time: None,
                profiles: servers.iter().map(|s| ProfileTarget::capture(s, None, EOS_ID)).collect(),
                backup_claims: backup_claims(servers, &[]),
                requested_at: Local::now(),
            };
            run_investigation(&request, &AtomicBool::new(false), |_, _, _| {})
        };

        // Valid bases with absent normal leaves (saves, cluster transfer leaf, sibling backups, PlayerProfile) stay ready.
        let clean = scan_servers(&[island.clone(), rag.clone()]);
        assert_eq!(clean.candidates.len(), 1);
        assert!(!clean.truncated && !clean.readiness.is_blocked(), "{:?}", clean.readiness.blockers);

        // Missing sibling backup base blocks readiness until restored.
        fs::remove_dir(&rag_backup_base).unwrap();
        let missing_backup = scan_servers(&[island.clone(), rag.clone()]);
        assert!(missing_backup.truncated && missing_backup.readiness.is_blocked());
        fs::create_dir(&rag_backup_base).unwrap();
        assert!(!scan_servers(&[island.clone(), rag.clone()]).readiness.is_blocked());

        // Regular file at an intermediate ancestor below valid install blocks readiness.
        let rag_game = Path::new(&rag.folder).join("ShooterGame");
        fs::create_dir_all(&rag_game).unwrap();
        let rag_saved = rag_game.join("Saved");
        fs::write(&rag_saved, b"not-a-dir").unwrap();
        let bad_ancestor = scan_servers(&[island.clone(), rag.clone()]);
        assert!(bad_ancestor.truncated && bad_ancestor.readiness.is_blocked());
        fs::remove_file(&rag_saved).unwrap();
        assert!(!scan_servers(&[island.clone(), rag.clone()]).readiness.is_blocked());

        // Regular file at cluster/clusters blocks readiness.
        let clusters_file = cluster.join("clusters");
        fs::write(&clusters_file, b"not-a-dir").unwrap();
        let bad_clusters = scan_servers(&[island.clone(), rag.clone()]);
        assert!(bad_clusters.truncated && bad_clusters.readiness.is_blocked());
        fs::remove_file(&clusters_file).unwrap();
        assert!(!scan_servers(&[island.clone(), rag.clone()]).readiness.is_blocked());

        // Regular file at PlayerProfile or an unreadable 0-byte sibling archive blocks readiness.
        let bad_player_dir = island_backups.join(PLAYER_FOLDER);
        fs::write(&bad_player_dir, b"not-a-dir").unwrap();
        let bad_player = scan_servers(&[island.clone(), rag.clone()]);
        assert!(bad_player.truncated && bad_player.readiness.is_blocked());
        fs::remove_file(&bad_player_dir).unwrap();

        let empty_sibling_zip = island_backups.join("TheIsland_WP_24.11.2026_14.05.00.zip");
        fs::write(&empty_sibling_zip, b"").unwrap();
        let bad_zip = scan_servers(&[island.clone(), rag.clone()]);
        assert!(bad_zip.truncated && bad_zip.readiness.is_blocked());
        fs::remove_file(&empty_sibling_zip).unwrap();
        assert!(!scan_servers(&[island.clone(), rag.clone()]).readiness.is_blocked());

        // Non-empty invalid cluster ID (configured or via launch override) cannot silently bypass cluster transfer scanning.
        let mut bad_cluster_rag = rag.clone();
        bad_cluster_rag.cluster_id = "../bad".into();
        let invalid_cluster = scan_servers(&[island.clone(), bad_cluster_rag]);
        assert!(invalid_cluster.truncated && invalid_cluster.readiness.is_blocked());

        let mut bad_override_rag = rag.clone();
        bad_override_rag.extra_args = "-clusterID=../bad".into();
        let invalid_override = scan_servers(&[island.clone(), bad_override_rag]);
        assert!(invalid_override.truncated && invalid_override.readiness.is_blocked());

        #[cfg(unix)]
        {
            let target = root.join("sym-target");
            fs::create_dir_all(&target).unwrap();
            let sym = rag_game.join("Saved");
            std::os::unix::fs::symlink(&target, &sym).unwrap();
            let live_sym = scan_servers(&[island.clone(), rag.clone()]);
            assert!(live_sym.truncated && live_sym.readiness.is_blocked());
            assert!(live_sym.issues.iter().any(|i| i.kind == SourceIssueKind::SymlinkSkipped));
            fs::remove_dir_all(&target).unwrap();
            let dangling_sym = scan_servers(&[island.clone(), rag.clone()]);
            assert!(dangling_sym.truncated && dangling_sym.readiness.is_blocked());
            assert!(dangling_sym.issues.iter().any(|i| i.kind == SourceIssueKind::SymlinkSkipped));
            fs::remove_file(&sym).unwrap();
            assert!(!scan_servers(&[island, rag]).readiness.is_blocked());
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_junctions_below_install_cluster_and_backup_bases_block_desktop_readiness() {
        let root = own_dir("desktop-r5-junctions");
        let cluster = root.join("cluster-shared");
        let island_backup_base = root.join("island-backups");
        let rag_backup_base = root.join("rag-backups");
        let mut island = make_server(&root, "island", "Island", "TheIsland_WP", "alpha");
        let mut rag = make_server(&root, "rag", "Ragnarok", "TheIsland_WP", "alpha");
        island.backup_dir = island_backup_base.to_string_lossy().into_owned();
        rag.backup_dir = rag_backup_base.to_string_lossy().into_owned();

        fs::create_dir_all(Path::new(&island.folder).join("ShooterGame")).unwrap();
        fs::create_dir_all(&rag.folder).unwrap();
        fs::create_dir_all(&cluster).unwrap();
        fs::create_dir_all(&island_backup_base).unwrap();
        fs::create_dir_all(&rag_backup_base).unwrap();

        let island_backups = island.backups_dir();
        write_zip(
            &island_backups.join("TheIsland_WP_24.11.2026_14.00.00.zip"),
            Some("island"),
            &[("TheIsland_WP.ark", b"world"), (&format!("{EOS_ID}.arkprofile"), b"profile")],
        );

        let scan = |servers: &[Server]| -> InvestigationReport {
            let request = InvestigationRequest {
                eos_id: EOS_ID.into(),
                known_names: Vec::new(),
                source_endpoint: Some("island".into()),
                destination_endpoint: Some("rag".into()),
                incident_time: None,
                profiles: servers.iter().map(|s| ProfileTarget::capture(s, None, EOS_ID)).collect(),
                backup_claims: backup_claims(servers, &[]),
                requested_at: Local::now(),
            };
            run_investigation(&request, &AtomicBool::new(false), |_, _, _| {})
        };
        let servers = [island.clone(), rag.clone()];
        let check = |blocked: bool, expect_symlink: bool| {
            let report = scan(&servers);
            assert_eq!(report.candidates.len(), 1);
            assert_eq!(report.truncated, blocked, "{:?}", report.issues);
            assert_eq!(report.readiness.is_blocked(), blocked, "{:?}", report.readiness.blockers);
            if expect_symlink {
                assert!(
                    report.issues.iter().any(|issue| issue.kind == SourceIssueKind::SymlinkSkipped),
                    "expected SymlinkSkipped issue: {:?}",
                    report.issues
                );
            }
        };

        check(false, false);

        // Live and dangling junction below a valid install base.
        let saved_target = root.join("redirect-saved");
        fs::create_dir_all(saved_target.join("SavedArks").join("TheIsland_WP")).unwrap();
        let saved_link = Path::new(&island.folder).join("ShooterGame").join("Saved");
        if !crate::paths::junction(&saved_link, &saved_target) {
            eprintln!("skipped: couldn't make a junction");
            return;
        }
        check(true, true);
        fs::remove_dir_all(&saved_target).unwrap();
        check(true, true);
        fs::remove_dir(&saved_link).unwrap();
        check(false, false);

        // Live and dangling junction below a valid cluster base.
        let cluster_target = root.join("redirect-clusters");
        fs::create_dir_all(cluster_target.join("alpha")).unwrap();
        let clusters_link = cluster.join("clusters");
        assert!(crate::paths::junction(&clusters_link, &cluster_target));
        check(true, true);
        fs::remove_dir_all(&cluster_target).unwrap();
        check(true, true);
        fs::remove_dir(&clusters_link).unwrap();
        check(false, false);

        // Dangling junction at PlayerProfile beneath the backup root.
        let player_target = root.join("redirect-player");
        fs::create_dir_all(&player_target).unwrap();
        let player_link = island_backups.join(PLAYER_FOLDER);
        assert!(crate::paths::junction(&player_link, &player_target));
        fs::remove_dir_all(&player_target).unwrap();
        check(true, true);
        fs::remove_dir(&player_link).unwrap();
        check(false, false);

        // Live junction-aliased sibling backup base cannot hide behind deduplication.
        fs::remove_dir(&rag_backup_base).unwrap();
        assert!(crate::paths::junction(&rag_backup_base, &island_backup_base));
        check(true, true);
        fs::remove_dir(&rag_backup_base).unwrap();
        fs::create_dir(&rag_backup_base).unwrap();
        check(false, false);
    }
}
