//! Host API read-only lost-character investigation route (O10: `POST /api/host/1/players/investigate`).
//!
//! Runs strictly read-only, bounded inspection on the host against authorized, visible server
//! profiles. Never mutates, renames, or deletes any server or backup file, never follows symbolic
//! links or junctions, never accepts filesystem paths from the client, and never leaks raw host
//! filesystem paths, hidden profiles, or secrets in the response.

use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use chrono::{DateTime, Local, NaiveDateTime, SecondsFormat, TimeZone, Utc};
use serde_json::{json, Value};

use crate::{
    backup::{self, listing_base, owner_of, PLAYER_FOLDER},
    banlist::{valid_id, ID_HELP},
    config::{HistoryEntry, Server},
    engine::{active_data_profile, same_folder, Engine, Live, State},
    ipc::{self, Redactor},
    launch,
    paths::{is_reparse, open_scan_dir, valid_transfer_component, ScanDir},
};

use super::{invalid_field, profiles, Caller, HostApi, Input, Result, OK};

pub(super) mod recovery;

/// Hard wall-clock budget for a single HTTP investigation request so slow drives stay well within
/// the desktop client's 10-second request wait and return partial findings instead of timing out.
const INVESTIGATE_TIMEOUT: Duration = Duration::from_secs(7);
const MAX_WORLD_ARCHIVES_PER_ROOT: usize = 200;
const MAX_PLAYER_ARCHIVES_PER_ROOT: usize = 200;
const MAX_CANDIDATES: usize = 250;
const MAX_LEADS: usize = 200;
const MAX_LEADS_PER_ARCHIVE: usize = 32;
const MAX_ISSUES: usize = 100;
const MAX_DIR_ENTRIES: usize = 50_000;
const MAX_ZIP_ENTRIES: usize = 500_000;
const MAX_PROFILE_VERIFY_BYTES: u64 = 64 * 1024 * 1024;
const EXPANSION_CHECK_THRESHOLD: u64 = 1024 * 1024;
const MAX_PROFILE_EXPANSION_RATIO: u64 = 1_000;
const MAX_TEXT_FIELD: usize = 256;
const MAX_DETAIL_FIELD: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    ClusterOrAll,
    All,
}

#[derive(Clone)]
struct ProfileTarget {
    endpoint: String,
    name: String,
    map: String,
    cluster_id: String,
    invalid_cluster_id: bool,
    live_state: State,
    roster_uncertain: bool,
    online_now: bool,
    online_account: String,
    online_survivor: String,
    history_entry: Option<HistoryEntry>,
    configured_saves: Option<PathBuf>,
    active_saves: Option<PathBuf>,
    configured_cluster_dir: Option<PathBuf>,
    active_cluster_dir: Option<PathBuf>,
    configured_backups: Option<PathBuf>,
    active_backups: Option<PathBuf>,
    install: PathBuf,
    backup_base: Option<PathBuf>,
    run_resolution_error: Option<String>,
}

impl ProfileTarget {
    fn still_current(&self, server: &Server, live: Option<&Live>, eos_id: &str, restricted: bool) -> bool {
        if self.endpoint != server.endpoint || (restricted && !ipc::visible(server)) {
            return false;
        }
        let current = Self::capture(server, live, eos_id);
        self.map == current.map
            && self.cluster_id == current.cluster_id
            && self.invalid_cluster_id == current.invalid_cluster_id
            && self.live_state == current.live_state
            && self.online_now == current.online_now
            && self.roster_uncertain == current.roster_uncertain
            && self.configured_saves == current.configured_saves
            && self.active_saves == current.active_saves
            && self.configured_cluster_dir == current.configured_cluster_dir
            && self.active_cluster_dir == current.active_cluster_dir
            && self.configured_backups == current.configured_backups
            && self.active_backups == current.active_backups
            && self.install == current.install
            && self.backup_base == current.backup_base
            && self.run_resolution_error == current.run_resolution_error
    }

    fn capture(server: &Server, live: Option<&Live>, eos_id: &str) -> Self {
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

    fn is_running_or_transitional(&self) -> bool {
        matches!(self.live_state, State::Starting | State::Running | State::Stopping)
    }

    fn saves_path_differs(&self) -> bool {
        matches!((&self.active_saves, &self.configured_saves), (Some(a), Some(c)) if a != c)
    }

    fn cluster_path_differs(&self) -> bool {
        matches!((&self.active_cluster_dir, &self.configured_cluster_dir), (Some(a), Some(c)) if a != c)
    }

    fn backups_path_differs(&self) -> bool {
        matches!((&self.active_backups, &self.configured_backups), (Some(a), Some(c)) if a != c)
    }
}

// Use the effective cluster on the captured run, including launch-line overrides.
// The sidebar selection is only a fallback when neither transfer endpoint was named.
fn retain_transfer_cluster(profiles: &mut Vec<ProfileTarget>, source: Option<&str>, destination: Option<&str>, sidebar: Option<&str>) {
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

use crate::backup::investigation::backup_claims;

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

#[derive(Clone, Copy, PartialEq, Eq)]
enum IssueKind {
    UnverifiedRun,
    Unreachable,
    SymlinkSkipped,
    Unreadable,
    RunningOrLocked,
    SaveJournal,
    Truncated,
}

impl IssueKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::UnverifiedRun => "unverified_run",
            Self::Unreachable => "unreachable",
            Self::SymlinkSkipped => "symlink_skipped",
            Self::Unreadable => "unreadable",
            Self::RunningOrLocked | Self::SaveJournal => "running_or_locked",
            Self::Truncated => "truncated",
        }
    }
}

struct SourceIssue {
    scope: String,
    kind: IssueKind,
    detail: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LiveKind {
    ActiveArkProfile,
    GameBackupProfileBak,
}

impl LiveKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::ActiveArkProfile => "active_arkprofile",
            Self::GameBackupProfileBak => "profilebak",
        }
    }
}

struct LiveFinding {
    endpoints: Vec<String>,
    server_names: Vec<String>,
    map: String,
    file_name: String,
    path_differs: bool,
    kind: LiveKind,
    size: u64,
    modified: Option<DateTime<Local>>,
    server_running: bool,
    save_in_progress: bool,
}

struct TransferClue {
    cluster_id: String,
    server_names: Vec<String>,
    file_name: String,
    path_differs: bool,
    size: u64,
    modified: Option<DateTime<Local>>,
    any_server_running: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CandidateSource {
    PlayerBackup,
    WorldBackup,
}

impl CandidateSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::PlayerBackup => "player_backup",
            Self::WorldBackup => "world_backup",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::PlayerBackup => "Player profile backup",
            Self::WorldBackup => "World backup",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum MapRelevance {
    ExpectedSource = 0,
    ExpectedDestination = 1,
    SameCluster = 2,
    OtherMap = 3,
}

impl MapRelevance {
    fn as_str(self) -> &'static str {
        match self {
            Self::ExpectedSource => "expected_source",
            Self::ExpectedDestination => "expected_destination",
            Self::SameCluster => "same_cluster",
            Self::OtherMap => "other_map",
        }
    }
}

struct BackupCandidate {
    endpoint: String,
    server_name: String,
    map: String,
    cluster_id: String,
    source: CandidateSource,
    archive_name: String,
    entry_name: String,
    entry_size: u64,
    archive_size: u64,
    profile_crc32: u32,
    timestamp: Option<DateTime<Local>>,
    manual: bool,
    relevance: MapRelevance,
    selection_reason: String,
    elapsed_text: String,
    progress_note: String,
}

struct UncertainLead {
    server_name: String,
    map: String,
    archive_name: String,
    entry_name: String,
    timestamp: Option<DateTime<Local>>,
    reason: String,
}

struct TimelineEvent {
    timestamp: Option<DateTime<Local>>,
    layer: &'static str,
    server_name: String,
    summary: String,
    detail: String,
}

struct Blocker {
    title: String,
    detail: String,
}

enum ExactProfileStatus {
    Verified { name: String, size: u64, crc32: u32 },
    Unverified { entry_name: String, reason: String },
    Missing,
}

struct ZipInspection {
    owner: Option<String>,
    profile: ExactProfileStatus,
    other_leads: Vec<(String, String)>,
    tribe_entries: usize,
    archive_unreadable: bool,
    archive_issue: Option<String>,
    truncated: bool,
    timed_out: bool,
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

enum EntryVerifyOutcome {
    Verified { size: u64, crc32: u32 },
    Failed { reason: String, archive_unreadable: bool },
    TimedOut,
}

fn verify_profile_entry_bounded(
    zip: &mut zip::ZipArchive<File>,
    exact_name: &str,
    max_bytes: u64,
    expansion_threshold: u64,
    max_expansion_ratio: u64,
    deadline: Instant,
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
        if Instant::now() >= deadline {
            return EntryVerifyOutcome::TimedOut;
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
    excluded_owners: &HashSet<String>,
    expected_profile_file: &str,
    expected_profile_bak: &str,
    eos_id: &str,
    deadline: Instant,
) -> io::Result<Option<ZipInspection>> {
    inspect_zip_profile_with_bounds(
        path,
        excluded_owners,
        expected_profile_file,
        expected_profile_bak,
        eos_id,
        MAX_PROFILE_VERIFY_BYTES,
        EXPANSION_CHECK_THRESHOLD,
        MAX_PROFILE_EXPANSION_RATIO,
        deadline,
    )
}

#[allow(clippy::too_many_arguments)]
fn inspect_zip_profile_with_bounds(
    path: &Path,
    excluded_owners: &HashSet<String>,
    expected_profile_file: &str,
    expected_profile_bak: &str,
    eos_id: &str,
    max_profile_bytes: u64,
    expansion_threshold: u64,
    max_expansion_ratio: u64,
    deadline: Instant,
) -> io::Result<Option<ZipInspection>> {
    let meta = fs::symlink_metadata(path)?;
    if is_reparse(&meta) || !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Expected a regular backup archive"));
    }
    let file = File::open(path)?;
    let _read = crate::paths::ArchiveRead::claim(&file)?;
    let mut zip = zip::ZipArchive::new(file).map_err(io::Error::other)?;
    // Profiles can share a backup folder. A tagged archive outside the
    // caller's scope must not contribute filenames, leads or tribe counts.
    let owner = owner_of(zip.comment()).map(str::to_owned);
    if owner.as_ref().is_some_and(|id| excluded_owners.contains(id)) {
        return Ok(None);
    }
    if zip.len() > MAX_ZIP_ENTRIES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Archive exceeds the maximum entry inspection limit",
        ));
    }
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
        if Instant::now() >= deadline {
            return Ok(Some(ZipInspection {
                owner,
                profile: ExactProfileStatus::Missing,
                other_leads,
                tribe_entries,
                archive_unreadable: false,
                archive_issue: None,
                truncated: true,
                timed_out: true,
            }));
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
    let mut timed_out = false;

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
            deadline,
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
            EntryVerifyOutcome::TimedOut => {
                timed_out = true;
                ExactProfileStatus::Missing
            }
        }
    } else {
        ExactProfileStatus::Missing
    };

    Ok(Some(ZipInspection {
        owner,
        profile,
        other_leads,
        tribe_entries,
        archive_unreadable,
        archive_issue,
        truncated: truncated || timed_out,
        timed_out,
    }))
}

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
                    kind: IssueKind::Unreachable,
                    detail: "Folder is offline or unreachable on the host".into(),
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
                    kind: IssueKind::SymlinkSkipped,
                    detail: "Skipped symbolic link or junction without following it".into(),
                },
            );
            None
        }
        ScanDir::Unreadable(err) => {
            *truncated = true;
            let detail = match err.kind() {
                io::ErrorKind::NotADirectory => "Expected a folder, found another type of file",
                io::ErrorKind::NotFound => "Base or ancestor folder is missing or inaccessible on the host",
                _ => "Could not inspect or list folder on the host",
            };
            push_issue(
                issues,
                truncated,
                SourceIssue {
                    scope: scope.to_string(),
                    kind: IssueKind::Unreadable,
                    detail: detail.into(),
                },
            );
            None
        }
    }
}

fn report_listing<T>(scope: &str, listing: &backup::investigation::Listing<T>, issues: &mut Vec<SourceIssue>, truncated: &mut bool) {
    for (present, kind, detail) in [
        (
            listing.symlink,
            IssueKind::SymlinkSkipped,
            "Skipped a linked archive without following it",
        ),
        (
            listing.unreadable,
            IssueKind::Unreadable,
            "A backup entry was unreadable, empty or not a regular file",
        ),
        (
            listing.truncated,
            IssueKind::Truncated,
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
    deadline: Instant,
    timed_out: &mut bool,
    live_profiles: &mut Vec<LiveFinding>,
    tribe_files_seen: &mut usize,
    truncated: &mut bool,
    issues: &mut Vec<SourceIssue>,
) {
    let scope = group.label();
    if Instant::now() >= deadline {
        *timed_out = true;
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
        if Instant::now() >= deadline {
            *timed_out = true;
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
                    kind: IssueKind::Truncated,
                    detail: format!("Stopped listing after {MAX_DIR_ENTRIES} entries"),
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
                    kind: IssueKind::Unreadable,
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
            LiveKind::ActiveArkProfile
        } else if lower == expected_profile_bak {
            LiveKind::GameBackupProfileBak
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
                        kind: IssueKind::SymlinkSkipped,
                        detail: "Skipped symlinked profile file without following it".into(),
                    },
                );
            }
            Ok(meta) if meta.is_file() => {
                matched.push((file_name, kind, meta.len(), meta.modified().ok().map(DateTime::<Local>::from)));
            }
            Ok(_) => {
                *truncated = true;
                push_issue(
                    issues,
                    truncated,
                    SourceIssue {
                        scope: scope.clone(),
                        kind: IssueKind::Unreadable,
                        detail: "Expected a regular player or transfer file".into(),
                    },
                );
            }
            Err(_) => {
                *truncated = true;
                push_issue(
                    issues,
                    truncated,
                    SourceIssue {
                        scope: scope.clone(),
                        kind: IssueKind::Unreadable,
                        detail: format!("Could not read profile metadata for {file_name}"),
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
                kind: if save_in_progress {
                    IssueKind::SaveJournal
                } else {
                    IssueKind::RunningOrLocked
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
    let path_differs = group.profiles.iter().any(|p| p.saves_path_differs());

    for (file_name, kind, size, modified) in matched {
        live_profiles.push(LiveFinding {
            endpoints: endpoints.clone(),
            server_names: server_names.clone(),
            map: map.clone(),
            file_name,
            path_differs,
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
    deadline: Instant,
    timed_out: &mut bool,
    transfer_clues: &mut Vec<TransferClue>,
    truncated: &mut bool,
    issues: &mut Vec<SourceIssue>,
) {
    let scope = format!("Cluster ({})", group.label());
    if Instant::now() >= deadline {
        *timed_out = true;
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
    let path_differs = group.profiles.iter().any(|p| p.cluster_path_differs());
    let server_names: Vec<String> = group.profiles.iter().map(|p| p.name.clone()).collect();
    let mut seen = 0usize;

    for entry in entries {
        if Instant::now() >= deadline {
            *timed_out = true;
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
                    kind: IssueKind::Truncated,
                    detail: format!("Stopped listing cluster folder after {MAX_DIR_ENTRIES} entries"),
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
                    kind: IssueKind::Unreadable,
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
                        kind: IssueKind::SymlinkSkipped,
                        detail: "Skipped symlinked transfer file without following it".into(),
                    },
                );
            }
            Ok(meta) if meta.is_file() => {
                transfer_clues.push(TransferClue {
                    cluster_id: cluster_id.clone(),
                    server_names: server_names.clone(),
                    file_name,
                    path_differs,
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
                        kind: IssueKind::Unreadable,
                        detail: "Expected a regular player or transfer file".into(),
                    },
                );
            }
            Err(_) => {
                *truncated = true;
                push_issue(
                    issues,
                    truncated,
                    SourceIssue {
                        scope: scope.clone(),
                        kind: IssueKind::Unreadable,
                        detail: format!("Could not read transfer file metadata for {file_name}"),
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
    excluded_owners: &HashSet<String>,
    eos_id: &str,
    expected_profile_file: &str,
    expected_profile_bak: &str,
    source_endpoint: Option<&str>,
    destination_endpoint: Option<&str>,
    target_cluster: Option<&str>,
    deadline: Instant,
    timed_out: &mut bool,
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
            push_issue(
                issues,
                truncated,
                SourceIssue {
                    scope: profile.name.clone(),
                    kind: IssueKind::RunningOrLocked,
                    detail: "Active backup folder on the host differs from the configured backup folder".into(),
                },
            );
        }
    }
    if Instant::now() >= deadline {
        *timed_out = true;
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

    // A. Per-player profile backups (`PlayerProfile/*.zip`).
    let player_dir = group.path.join(PLAYER_FOLDER);
    if Instant::now() >= deadline {
        *timed_out = true;
        *truncated = true;
        return;
    }
    if let Some(entries) = check_readable_dir(&scope, &player_dir, Some(&group.path), issues, truncated) {
        let unambiguous = group.profiles.len() == 1 && claims.unique_owner(&group.path);
        let listing = backup::investigation::newest(
            entries,
            MAX_DIR_ENTRIES,
            MAX_PLAYER_ARCHIVES_PER_ROOT,
            || Instant::now() >= deadline,
            |path| {
                backup::parse_player_zip(path)
                    .filter(|pb| pb.id.eq_ignore_ascii_case(eos_id))
                    .map(|pb| pb.at)
            },
        );
        report_listing(&scope, &listing, issues, truncated);
        if listing.stopped {
            *timed_out = true;
            *truncated = true;
            return;
        }
        for ((_, path), archive_size) in listing.files.into_iter().rev() {
            let Some(pb) = backup::parse_player_zip(&path) else {
                *truncated = true;
                continue;
            };
            if Instant::now() >= deadline {
                *timed_out = true;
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
                        kind: IssueKind::Truncated,
                        detail: "Reached the investigation candidate limit".into(),
                    },
                );
                break;
            }
            let archive_name = file_name_of(&pb.path);
            if fs::symlink_metadata(&pb.path).is_ok_and(|m| is_reparse(&m)) {
                *truncated = true;
                push_issue(
                    issues,
                    truncated,
                    SourceIssue {
                        scope: scope.clone(),
                        kind: IssueKind::SymlinkSkipped,
                        detail: format!("Skipped symlinked player backup archive ({archive_name})"),
                    },
                );
                continue;
            }
            *archives_inspected += 1;
            match inspect_zip_profile(
                &pb.path,
                excluded_owners,
                expected_profile_file,
                expected_profile_bak,
                eos_id,
                deadline,
            ) {
                Ok(None) => {
                    *archives_inspected -= 1;
                    continue;
                }
                Ok(Some(inspected)) => {
                    *truncated |= inspected.truncated || inspected.timed_out;
                    if inspected.timed_out {
                        *timed_out = true;
                        *truncated = true;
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
                                kind: IssueKind::Unreadable,
                                detail: format!("{detail} ({archive_name})"),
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
                                    archive_name: archive_name.clone(),
                                    entry_name,
                                    entry_size,
                                    archive_size,
                                    profile_crc32: crc32,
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
                                        archive_name: archive_name.clone(),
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
                                    archive_name: archive_name.clone(),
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
                                    archive_name: archive_name.clone(),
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
                                archive_name: archive_name.clone(),
                                entry_name,
                                timestamp: pb.at,
                                reason: note,
                            },
                        );
                    }
                }
                Err(err) => {
                    *unreadable_archives += 1;
                    *truncated = true;
                    let (kind, detail) = if err.kind() == io::ErrorKind::WouldBlock {
                        (
                            IssueKind::RunningOrLocked,
                            format!(
                                "Another backup on this drive is being checked, so {archive_name} wasn't. Check again when that is done."
                            ),
                        )
                    } else {
                        (
                            IssueKind::Unreadable,
                            format!("Player backup archive could not be verified ({archive_name})"),
                        )
                    };
                    push_issue(
                        issues,
                        truncated,
                        SourceIssue {
                            scope: scope.clone(),
                            kind,
                            detail,
                        },
                    );
                }
            }
        }
    }

    // B. World backups (`<backups_dir>/*.zip`).
    let listing = backup::investigation::newest(
        world_entries,
        MAX_DIR_ENTRIES,
        MAX_WORLD_ARCHIVES_PER_ROOT,
        || Instant::now() >= deadline,
        backup::stamp_of,
    );
    report_listing(&scope, &listing, issues, truncated);
    if listing.stopped {
        *timed_out = true;
        *truncated = true;
        return;
    }
    for ((when, archive_path), archive_size) in listing.files.into_iter().rev() {
        if Instant::now() >= deadline {
            *timed_out = true;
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
                    kind: IssueKind::Truncated,
                    detail: "Reached the investigation candidate limit".into(),
                },
            );
            break;
        }
        let archive_name = file_name_of(&archive_path);
        if fs::symlink_metadata(&archive_path).is_ok_and(|m| is_reparse(&m)) {
            *truncated = true;
            push_issue(
                issues,
                truncated,
                SourceIssue {
                    scope: scope.clone(),
                    kind: IssueKind::SymlinkSkipped,
                    detail: format!("Skipped symlinked world backup archive ({archive_name})"),
                },
            );
            continue;
        }
        *archives_inspected += 1;
        let inspected = match inspect_zip_profile(
            &archive_path,
            excluded_owners,
            expected_profile_file,
            expected_profile_bak,
            eos_id,
            deadline,
        ) {
            Ok(None) => {
                *archives_inspected -= 1;
                continue;
            }
            Ok(Some(inspected)) => inspected,
            Err(err) => {
                *unreadable_archives += 1;
                *truncated = true;
                let (kind, detail) = if err.kind() == io::ErrorKind::WouldBlock {
                    (
                        IssueKind::RunningOrLocked,
                        format!("Another backup on this drive is being checked, so {archive_name} wasn't. Check again when that is done."),
                    )
                } else {
                    (
                        IssueKind::Unreadable,
                        format!("World backup archive could not be verified ({archive_name})"),
                    )
                };
                push_issue(
                    issues,
                    truncated,
                    SourceIssue {
                        scope: scope.clone(),
                        kind,
                        detail,
                    },
                );
                continue;
            }
        };
        *truncated |= inspected.truncated || inspected.timed_out;
        if inspected.timed_out {
            *timed_out = true;
            *truncated = true;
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
                    kind: IssueKind::Unreadable,
                    detail: format!("{detail} ({archive_name})"),
                },
            );
        }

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
                        archive_name: archive_name.clone(),
                        entry_name,
                        entry_size,
                        archive_size,
                        profile_crc32: crc32,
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
                            Some(_) => reasons.push("archive owner belongs to a different profile".to_string()),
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
                            archive_name: archive_name.clone(),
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
                        archive_name: archive_name.clone(),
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
                    archive_name: archive_name.clone(),
                    entry_name,
                    timestamp: Some(when),
                    reason: note,
                },
            );
        }
    }
}

fn rank_candidates(
    candidates: &mut [BackupCandidate],
    source_endpoint: Option<&str>,
    destination_endpoint: Option<&str>,
    incident_time: Option<DateTime<Local>>,
    now: DateTime<Local>,
) {
    let incident_key = |ts: Option<DateTime<Local>>| -> (u8, i64) {
        match (incident_time, ts) {
            (Some(incident), Some(at)) => {
                let delta = incident.signed_duration_since(at).num_seconds();
                if delta >= 0 {
                    (0, delta)
                } else {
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
            .then_with(|| a.archive_name.cmp(&b.archive_name))
    });

    for (place, candidate) in candidates.iter_mut().enumerate() {
        candidate.elapsed_text = candidate
            .timestamp
            .map_or_else(|| "Unknown age".into(), |ts| format_elapsed(now, ts));

        let map_reason = match candidate.relevance {
            MapRelevance::ExpectedSource => "From the first server chosen",
            MapRelevance::ExpectedDestination => "From the second server chosen",
            MapRelevance::SameCluster => "From the same cluster",
            MapRelevance::OtherMap => {
                if source_endpoint.is_none() && destination_endpoint.is_none() {
                    "From one of your servers"
                } else {
                    "From another server"
                }
            }
        };

        let time_reason = match (incident_time, candidate.timestamp) {
            (Some(incident), Some(ts)) => {
                let diff = incident.signed_duration_since(ts).num_seconds();
                if diff >= 0 {
                    format!("made {} before the transfer", format_seconds(diff as u64))
                } else {
                    format!("made {} after the transfer", format_seconds(diff.unsigned_abs()))
                }
            }
            (_, Some(_)) if place == 0 => format!("the newest there ({})", candidate.elapsed_text),
            (_, Some(_)) => format!("made {}", candidate.elapsed_text),
            (_, None) => "its time isn't known".into(),
        };

        candidate.selection_reason = format!("{map_reason}, {time_reason}");
        candidate.progress_note = match candidate.timestamp {
            Some(ts) => format!(
                "Anything the player did after {} is not in this backup.",
                ts.with_timezone(&Utc).format("%Y-%m-%d %H:%M UTC")
            ),
            None => "Anything the player did after this backup was made is not in this backup.".into(),
        };
    }
}

#[allow(clippy::too_many_arguments)]
fn assess_readiness(
    eos_id: &str,
    profiles: &[ProfileTarget],
    source_endpoint: Option<&str>,
    destination_endpoint: Option<&str>,
    live_profiles: &[LiveFinding],
    transfer_clues: &[TransferClue],
    candidates: &[BackupCandidate],
    issues: &[SourceIssue],
    unreadable_archives: usize,
    timed_out: bool,
    truncated: bool,
) -> Vec<Blocker> {
    let mut blockers = Vec::new();
    let plural = |count: usize, word: &str| format!("{count} {word}{}", if count == 1 { "" } else { "s" });

    let incomplete_issues = issues
        .iter()
        .filter(|issue| {
            matches!(
                issue.kind,
                IssueKind::UnverifiedRun | IssueKind::Unreachable | IssueKind::SymlinkSkipped | IssueKind::Unreadable
            )
        })
        .count();
    let unread = incomplete_issues > 0 || unreadable_archives > 0 || timed_out;
    // A place that can't be read leaves the check unfinished too, and is said for itself below.
    if issues.iter().any(|issue| issue.kind == IssueKind::Truncated) || (truncated && !unread) {
        blockers.push(Blocker {
            title: "Incomplete check".into(),
            detail: "The check reached a limit, so some files weren't looked at. See what is listed below before you restore anything."
                .into(),
        });
    }

    if !valid_id(eos_id) {
        blockers.push(Blocker {
            title: "The player ID isn't complete".into(),
            detail: ID_HELP.into(),
        });
    }

    if !transfer_clues.is_empty() {
        blockers.push(Blocker {
            title: "The player may be between servers".into(),
            detail: format!(
                "Found {} of theirs in the cluster. See if they can still join a server in game before you restore anything.",
                plural(transfer_clues.len(), "transfer file")
            ),
        });
    }

    let non_empty_active: Vec<&LiveFinding> = live_profiles
        .iter()
        .filter(|p| p.kind == LiveKind::ActiveArkProfile && p.size > 0)
        .collect();
    if non_empty_active.len() > 1 {
        let maps: Vec<String> = non_empty_active.iter().map(|p| p.server_names.join(", ")).collect();
        blockers.push(Blocker {
            title: "This player is on more than one server".into(),
            detail: format!(
                "Their character is saved on {}. Find out which one is right before you restore anything.",
                maps.join("; ")
            ),
        });
    }

    if issues.iter().any(|issue| issue.kind == IssueKind::SaveJournal) || live_profiles.iter().any(|finding| finding.save_in_progress) {
        blockers.push(Blocker {
            title: "A save may not be finished".into(),
            detail: "A server may still be saving, or it stopped in the middle of a save. Make sure its save is finished and check again."
                .into(),
        });
    }

    if profiles.iter().any(|profile| profile.online_now) {
        blockers.push(Blocker {
            title: "The player is online".into(),
            detail: "Wait until they have left and check again.".into(),
        });
    }

    let relevant_running: Vec<&str> = profiles
        .iter()
        .filter(|p| {
            p.live_state == State::Busy
                || (p.live_state != State::Stopped
                    && (source_endpoint == Some(p.endpoint.as_str())
                        || destination_endpoint == Some(p.endpoint.as_str())
                        || candidates.iter().any(|c| c.endpoint == p.endpoint)
                        || live_profiles
                            .iter()
                            .any(|l| l.endpoints.contains(&p.endpoint) && (l.server_running || l.save_in_progress))))
        })
        .map(|p| p.name.as_str())
        .collect();
    if !relevant_running.is_empty() {
        blockers.push(Blocker {
            title: "Servers are still running".into(),
            detail: format!(
                "Still running or busy: {}. Stop every server in the cluster, wait until they are done and check again.",
                relevant_running.join(", ")
            ),
        });
    }

    if unread {
        blockers.push(Blocker {
            title: "Some places couldn't be read".into(),
            detail: if timed_out {
                format!(
                    "The check ran out of time before it had looked everywhere ({} and {} couldn't be read). Stop the cluster or search less, then check again.",
                    plural(incomplete_issues, "place"),
                    plural(unreadable_archives, "backup file")
                )
            } else {
                "The list below says why for each. Put that right, for example by connecting a missing drive, and check again.".into()
            },
        });
    }

    if candidates.is_empty() {
        blockers.push(Blocker {
            title: "No backup to restore from".into(),
            detail: "No readable backup from your servers has this player. If you keep copies somewhere else, put one in the server's backup folder and check again.".into(),
        });
    }

    blockers
}

fn file_name_of(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn utc_opt(dt: Option<DateTime<Local>>) -> Value {
    dt.map_or(Value::Null, |d| {
        json!(d.with_timezone(&Utc).to_rfc3339_opts(SecondsFormat::Secs, true))
    })
}

fn parse_seen_local(text: &str) -> Option<DateTime<Local>> {
    let trimmed = text.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Local));
    }
    let dt = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M").ok()?;
    Local.from_local_datetime(&dt).earliest()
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

fn format_size(bytes: u64) -> String {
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
        format!("{} ahead of host clock", format_seconds(secs.unsigned_abs()))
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

fn parse_optional_profile_id(input: &Input, field: &str) -> Result<Option<String>> {
    match input.0.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if trimmed.len() > 128 || trimmed.chars().any(char::is_control) {
                return Err(invalid_field(field, "Profile ID is invalid"));
            }
            Ok(Some(trimmed.to_owned()))
        }
        Some(_) => Err(invalid_field(field, "Expected a profile ID string or null")),
    }
}

fn parse_optional_scope(input: &Input) -> Result<Scope> {
    match input.0.get("scope") {
        None | Some(Value::Null) => Ok(Scope::ClusterOrAll),
        Some(Value::String(raw)) => match raw.trim() {
            "" | "cluster" => Ok(Scope::ClusterOrAll),
            "all" => Ok(Scope::All),
            _ => Err(invalid_field("scope", "Scope must be \"cluster\" or \"all\"")),
        },
        Some(_) => Err(invalid_field("scope", "Scope must be \"cluster\" or \"all\"")),
    }
}

fn parse_optional_incident_time(input: &Input) -> Result<Option<DateTime<Local>>> {
    match input.0.get("incidentTimeUtc") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            DateTime::parse_from_rfc3339(trimmed)
                .map(|dt| Some(dt.with_timezone(&Local)))
                .map_err(|_| invalid_field("incidentTimeUtc", "Use an ISO-8601 UTC timestamp such as 2026-11-24T14:30:00Z"))
        }
        Some(_) => Err(invalid_field(
            "incidentTimeUtc",
            "Expected an ISO-8601 UTC timestamp string or null",
        )),
    }
}

impl HostApi<'_> {
    /// Contract: `POST /api/host/1/players/investigate`
    /// `{hostId, eosId, sourceProfileId?, destinationProfileId?, incidentTimeUtc?, scope?, anchorProfileId?}`,
    /// operation `survivorInvestigate`, read set.
    ///
    /// Strictly read-only cross-profile investigation over visible profiles. Never accepts or
    /// returns raw host filesystem paths, never follows symlinks, never mutates disk state, and
    /// redacts all secrets.
    pub(super) fn investigate_survivor(&self, engine: &Engine, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(
            body,
            &["hostId", "eosId"],
            &[
                "sourceProfileId",
                "destinationProfileId",
                "incidentTimeUtc",
                "scope",
                "anchorProfileId",
            ],
        )?;
        self.check_host(&input)?;

        let eos_raw = input.text("eosId")?.trim();
        if !valid_id(eos_raw) {
            return Err(invalid_field("eosId", ID_HELP));
        }
        let eos_id = eos_raw.to_ascii_lowercase();
        let source_ep = parse_optional_profile_id(&input, "sourceProfileId")?;
        let dest_ep = parse_optional_profile_id(&input, "destinationProfileId")?;
        let anchor_ep = parse_optional_profile_id(&input, "anchorProfileId")?;
        let incident_time = parse_optional_incident_time(&input)?;
        let scope = parse_optional_scope(&input)?;

        // Capture immutable snapshots under short locks, filtering hidden profiles for legacy/tool callers.
        let (profiles_list, excluded_owners, claims, redactor) = {
            let config = engine.config();
            let live = engine.live();
            let secrets = config.secret_values();
            let redactor = Redactor::with_live_secrets(secrets, &live);

            let visible_indices: Vec<usize> = config
                .servers
                .iter()
                .enumerate()
                .filter(|(_, s)| !s.endpoint.is_empty() && (!caller.tool_controls || ipc::visible(s)))
                .map(|(i, _)| i)
                .collect();

            // Validate every named profile exists AND is visible to this caller (404 otherwise).
            for named in [source_ep.as_deref(), dest_ep.as_deref(), anchor_ep.as_deref()]
                .into_iter()
                .flatten()
            {
                if !visible_indices.iter().any(|&i| config.servers[i].endpoint == named) {
                    return Err(profiles::no_server());
                }
            }

            let mut targets: Vec<ProfileTarget> = visible_indices
                .into_iter()
                .map(|i| ProfileTarget::capture(&config.servers[i], live.get(i), &eos_id))
                .collect();
            if scope == Scope::ClusterOrAll {
                retain_transfer_cluster(&mut targets, source_ep.as_deref(), dest_ep.as_deref(), anchor_ep.as_deref());
            }

            let mut excluded: HashSet<_> = config.servers.iter().map(|s| s.endpoint.clone()).collect();
            for target in &targets {
                excluded.remove(&target.endpoint);
            }
            (targets, excluded, backup_claims(&config.servers, &live), redactor)
        };

        let requested_at = Local::now();
        let deadline = Instant::now() + INVESTIGATE_TIMEOUT;
        let expected_profile_file = format!("{eos_id}.arkprofile");
        let expected_profile_bak = format!("{eos_id}.profilebak");

        let mut account_names = Vec::new();
        let mut survivor_names = Vec::new();
        let mut issues = Vec::new();
        let mut truncated = false;
        let mut timeline = Vec::new();

        let mut timed_out = false;
        for profile in &profiles_list {
            if Instant::now() >= deadline {
                timed_out = true;
                truncated = true;
                break;
            }
            let problem = if let Some(why) = &profile.run_resolution_error {
                Some((IssueKind::UnverifiedRun, redactor.text(why, MAX_DETAIL_FIELD)))
            } else if let Some(detail) = backup::investigation::coverage_problem(
                &profile.install,
                profile.active_saves.as_deref(),
                profile.active_cluster_dir.as_deref(),
            ) {
                Some((IssueKind::Unreadable, detail.to_owned()))
            } else if profile.invalid_cluster_id || (!profile.cluster_id.trim().is_empty() && profile.active_cluster_dir.is_none()) {
                Some((
                    IssueKind::Unreadable,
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
                        kind,
                        detail,
                    },
                );
            }
            if profile.online_now {
                push_unique_ci(&mut account_names, &redactor.text(&profile.online_account, MAX_TEXT_FIELD));
                push_unique_ci(&mut survivor_names, &redactor.text(&profile.online_survivor, MAX_TEXT_FIELD));
                timeline.push(TimelineEvent {
                    timestamp: Some(requested_at),
                    layer: "account",
                    server_name: profile.name.clone(),
                    summary: if profile.roster_uncertain {
                        "On the server's player list, which may be out of date. They may be online.".into()
                    } else {
                        "Currently online".into()
                    },
                    detail: format!(
                        "Map: {}, survivor: {}",
                        profile.map,
                        non_empty_or(&redactor.text(&profile.online_survivor, MAX_TEXT_FIELD), "unknown")
                    ),
                });
            }
            if let Some(history) = &profile.history_entry {
                let clean_acct = redactor.text(&history.name, MAX_TEXT_FIELD);
                let clean_surv = redactor.text(&history.profile, MAX_TEXT_FIELD);
                push_unique_ci(&mut account_names, &clean_acct);
                push_unique_ci(&mut survivor_names, &clean_surv);
                let last_dt = parse_seen_local(&history.last_seen);
                let session_word = if history.sessions == 1 { "session" } else { "sessions" };
                timeline.push(TimelineEvent {
                    timestamp: last_dt,
                    layer: "account",
                    server_name: profile.name.clone(),
                    summary: format!("Last seen in history ({} {session_word})", history.sessions),
                    detail: format!(
                        "Map: {}, account: {}, survivor: {}",
                        profile.map,
                        non_empty_or(&clean_acct, "unknown"),
                        non_empty_or(&clean_surv, "unknown")
                    ),
                });
            }
        }

        let save_groups = deduplicate_roots(
            profiles_list
                .iter()
                .filter_map(|p| p.active_saves.as_ref().map(|path| (path.clone(), p))),
        );
        let cluster_groups = deduplicate_roots(
            profiles_list
                .iter()
                .filter_map(|p| p.active_cluster_dir.as_ref().map(|path| (path.clone(), p))),
        );
        let backup_groups = deduplicate_roots(
            profiles_list
                .iter()
                .filter_map(|p| p.active_backups.as_ref().map(|path| (path.clone(), p))),
        );

        let mut live_profiles = Vec::new();
        let mut transfer_clues = Vec::new();
        let mut candidates = Vec::new();
        let mut uncertain_leads = Vec::new();
        let mut archives_inspected = 0usize;
        let mut unreadable_archives = 0usize;
        let mut tribe_files_seen = 0usize;

        for group in &save_groups {
            if Instant::now() >= deadline {
                timed_out = true;
                truncated = true;
                break;
            }
            scan_save_root(
                group,
                &expected_profile_file,
                &expected_profile_bak,
                deadline,
                &mut timed_out,
                &mut live_profiles,
                &mut tribe_files_seen,
                &mut truncated,
                &mut issues,
            );
        }

        if !timed_out {
            for group in &cluster_groups {
                if Instant::now() >= deadline {
                    timed_out = true;
                    truncated = true;
                    break;
                }
                scan_cluster_root(
                    group,
                    &eos_id,
                    deadline,
                    &mut timed_out,
                    &mut transfer_clues,
                    &mut truncated,
                    &mut issues,
                );
            }
        }

        let target_cluster = source_ep
            .as_deref()
            .or(dest_ep.as_deref())
            .and_then(|ep| profiles_list.iter().find(|p| p.endpoint == ep))
            .map(|p| p.cluster_id.as_str())
            .filter(|c| !c.trim().is_empty());

        if !timed_out {
            for group in &backup_groups {
                if Instant::now() >= deadline {
                    timed_out = true;
                    truncated = true;
                    break;
                }
                scan_backup_root(
                    group,
                    &claims,
                    &excluded_owners,
                    &eos_id,
                    &expected_profile_file,
                    &expected_profile_bak,
                    source_ep.as_deref(),
                    dest_ep.as_deref(),
                    target_cluster,
                    deadline,
                    &mut timed_out,
                    &mut candidates,
                    &mut uncertain_leads,
                    &mut archives_inspected,
                    &mut unreadable_archives,
                    &mut tribe_files_seen,
                    &mut truncated,
                    &mut issues,
                );
            }
        }

        rank_candidates(
            &mut candidates,
            source_ep.as_deref(),
            dest_ep.as_deref(),
            incident_time,
            requested_at,
        );

        for live in &live_profiles {
            let kind_label = match live.kind {
                LiveKind::ActiveArkProfile => "Current survivor profile on disk",
                LiveKind::GameBackupProfileBak => "Game .profilebak copy on disk",
            };
            timeline.push(TimelineEvent {
                timestamp: live.modified,
                layer: "survivor",
                server_name: live.server_names.join(", "),
                summary: format!("{kind_label} ({})", format_size(live.size)),
                detail: format!("Map: {}, file: {}", live.map, live.file_name),
            });
        }

        for clue in &transfer_clues {
            timeline.push(TimelineEvent {
                timestamp: clue.modified,
                layer: "transfer_clue",
                server_name: clue.server_names.join(", "),
                summary: format!("Cluster transfer file clue: {} ({})", clue.file_name, format_size(clue.size)),
                detail: format!("Cluster {}", clue.cluster_id),
            });
        }

        for candidate in candidates.iter().take(20) {
            timeline.push(TimelineEvent {
                timestamp: candidate.timestamp,
                layer: "survivor",
                server_name: candidate.server_name.clone(),
                summary: format!("{} ({})", candidate.source.label(), format_size(candidate.entry_size)),
                detail: format!("{}, {}", candidate.archive_name, candidate.selection_reason),
            });
        }

        timeline.sort_by_key(|event| std::cmp::Reverse(event.timestamp));

        let blockers = assess_readiness(
            &eos_id,
            &profiles_list,
            source_ep.as_deref(),
            dest_ep.as_deref(),
            &live_profiles,
            &transfer_clues,
            &candidates,
            &issues,
            unreadable_archives,
            timed_out,
            truncated,
        );

        let scanned_at_utc = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
        let clean = |s: &str, cap: usize| redactor.text(s, cap);

        let live_json: Vec<Value> = live_profiles
            .iter()
            .map(|l| {
                json!({
                    "profileIds": l.endpoints,
                    "serverNames": l.server_names.iter().map(|n| clean(n, MAX_TEXT_FIELD)).collect::<Vec<_>>(),
                    "map": l.map,
                    "fileName": clean(&l.file_name, MAX_TEXT_FIELD),
                    "pathDiffers": l.path_differs,
                    "kind": l.kind.as_str(),
                    "sizeBytes": l.size,
                    "modifiedUtc": utc_opt(l.modified),
                    "serverRunning": l.server_running,
                    "saveInProgress": l.save_in_progress,
                })
            })
            .collect();

        let clues_json: Vec<Value> = transfer_clues
            .iter()
            .map(|c| {
                json!({
                    "clusterId": clean(&c.cluster_id, MAX_TEXT_FIELD),
                    "serverNames": c.server_names.iter().map(|n| clean(n, MAX_TEXT_FIELD)).collect::<Vec<_>>(),
                    "fileName": clean(&c.file_name, MAX_TEXT_FIELD),
                    "pathDiffers": c.path_differs,
                    "sizeBytes": c.size,
                    "modifiedUtc": utc_opt(c.modified),
                    "anyServerRunning": c.any_server_running,
                })
            })
            .collect();

        let complete = blockers.is_empty()
            && transfer_clues.is_empty()
            && issues.is_empty()
            && !truncated
            && !timed_out
            && caller.allows_backup_route(super::Route::PreviewRestore(""));
        let candidates_json: Vec<Value> = candidates
            .iter()
            .map(|c| {
                json!({
                    "profileId": c.endpoint,
                    "serverName": clean(&c.server_name, MAX_TEXT_FIELD),
                    "map": c.map,
                    "clusterId": clean(&c.cluster_id, MAX_TEXT_FIELD),
                    "source": c.source.as_str(),
                    "archiveName": clean(&c.archive_name, MAX_TEXT_FIELD),
                    "entryName": clean(&c.entry_name, MAX_TEXT_FIELD),
                    "entrySizeBytes": c.entry_size,
                    "recoveryRevision": if complete { recovery::candidate_revision(engine, c, &profiles_list, &live_profiles, caller.tool_controls) } else {None},
                    "incidentTimeUtc": utc_opt(incident_time),
                    "archiveSizeBytes": c.archive_size,
                    "profileCrc32": format!("{:08x}", c.profile_crc32),
                    "timestampUtc": utc_opt(c.timestamp),
                    "manual": c.manual,
                    "relevance": c.relevance.as_str(),
                    "selectionReason": clean(&c.selection_reason, MAX_DETAIL_FIELD),
                    "elapsedText": clean(&c.elapsed_text, MAX_TEXT_FIELD),
                    "progressNote": clean(&c.progress_note, MAX_DETAIL_FIELD),
                })
            })
            .collect();

        let leads_json: Vec<Value> = uncertain_leads
            .iter()
            .map(|l| {
                json!({
                    "serverName": clean(&l.server_name, MAX_TEXT_FIELD),
                    "map": l.map,
                    "archiveName": clean(&l.archive_name, MAX_TEXT_FIELD),
                    "entryName": clean(&l.entry_name, MAX_TEXT_FIELD),
                    "timestampUtc": utc_opt(l.timestamp),
                    "reason": clean(&l.reason, MAX_DETAIL_FIELD),
                })
            })
            .collect();

        let timeline_json: Vec<Value> = timeline
            .iter()
            .map(|e| {
                json!({
                    "timestampUtc": utc_opt(e.timestamp),
                    "layer": e.layer,
                    "serverName": clean(&e.server_name, MAX_TEXT_FIELD),
                    "summary": clean(&e.summary, MAX_TEXT_FIELD),
                    "detail": clean(&e.detail, MAX_DETAIL_FIELD),
                })
            })
            .collect();

        let issues_json: Vec<Value> = issues
            .iter()
            .map(|i| {
                json!({
                    "scope": clean(&i.scope, MAX_TEXT_FIELD),
                    "kind": i.kind.as_str(),
                    "detail": clean(&i.detail, MAX_DETAIL_FIELD),
                })
            })
            .collect();

        let blockers_json: Vec<Value> = blockers
            .iter()
            .map(|b| {
                json!({
                    "title": clean(&b.title, MAX_TEXT_FIELD),
                    "detail": clean(&b.detail, MAX_DETAIL_FIELD),
                })
            })
            .collect();

        // A long archive read can outlast a profile edit or the caller's access.
        // Discard the whole report so even aggregate counts stay private.
        {
            let config = engine.config();
            let live = engine.live();
            if claims != backup_claims(&config.servers, &live) {
                return Err(profiles::no_server());
            }
            for target in &profiles_list {
                let index = config
                    .servers
                    .iter()
                    .position(|s| s.endpoint == target.endpoint)
                    .ok_or_else(profiles::no_server)?;
                if !target.still_current(&config.servers[index], live.get(index), &eos_id, caller.tool_controls) {
                    return Err(profiles::no_server());
                }
            }
        }
        Ok((
            OK,
            json!({
                "eosId": eos_id,
                "accountNames": account_names,
                "survivorNames": survivor_names,
                "scannedAtUtc": scanned_at_utc,
                "timedOut": timed_out,
                "profilesChecked": profiles_list.len(),
                "saveRootsChecked": save_groups.len(),
                "clusterRootsChecked": cluster_groups.len(),
                "backupRootsChecked": backup_groups.len(),
                "archivesInspected": archives_inspected,
                "unreadableArchives": unreadable_archives,
                "truncated": truncated,
                "tribeFilesSeen": tribe_files_seen,
                "liveProfiles": live_json,
                "transferClues": clues_json,
                "candidates": candidates_json,
                "uncertainLeads": leads_json,
                "timeline": timeline_json,
                "issues": issues_json,
                "readiness": {
                    "blocked": !blockers_json.is_empty(),
                    "blockers": blockers_json,
                },
            }),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::Config,
        host::{
            api::{Authentication, PROBE},
            TestClock, TestRandom,
        },
        paths::own_dir,
    };
    use std::sync::Arc;

    const AUTH: &str = "Bearer synthetic-o10-test";
    const HOST_ID: &str = "o10-fixture-host";
    const EOS_ID: &str = "000e11a3b2c4d5e6f708192a3b4c5d6e";
    const OTHER_ID: &str = "111e11a3b2c4d5e6f708192a3b4c5d6e";

    fn with_api(servers: Vec<Server>, test: impl FnOnce(&HostApi<'_>, &Arc<Engine>, &TestClock)) {
        let dir = own_dir("host-player-ops");
        let clock = Arc::new(TestClock::new(1_700_000_000_000));
        let random = TestRandom::new(71);
        let api = HostApi::open_with_key(&dir, HOST_ID.to_string(), b"fixture", &clock, &random, 4).unwrap();
        let engine = Engine::new(
            Config {
                servers,
                no_save: true,
                ..Config::default()
            },
            false,
        );
        test(&api, &engine, &clock);
    }

    fn write_zip(path: &Path, owner: Option<&str>, entries: &[(&str, &[u8])]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let comment = owner.map(|ep| format!("ArkServerHub backup v1 owner={ep}"));
        backup::zip_of(path, entries.iter().copied(), comment, zip::write::SimpleFileOptions::default());
    }

    #[test]
    fn investigation_discards_a_report_after_access_or_target_changes() {
        let mut server = Server {
            endpoint: "one".into(),
            tool_access: crate::config::CONTROL,
            ..Default::default()
        };
        let snapshot = ProfileTarget::capture(&server, None, EOS_ID);
        assert!(snapshot.still_current(&server, None, EOS_ID, true));
        server.tool_access = 0;
        assert!(!snapshot.still_current(&server, None, EOS_ID, true));
        server.backup_dir = "different-backups".into();
        assert!(!snapshot.still_current(&server, None, EOS_ID, false));
        let live = Live {
            state: State::Running,
            applied_line: "Ragnarok_WP?listen".into(),
            ..Live::default()
        };
        server.map = "TheIsland_WP".into();
        assert_eq!(ProfileTarget::capture(&server, Some(&live), EOS_ID).map, "Ragnarok_WP");
    }

    #[test]
    fn survivor_investigate_validates_inputs_and_advertises_capability() {
        let server = Server {
            name: "Island".into(),
            endpoint: "island".into(),
            map: "TheIsland_WP".into(),
            ..Server::default()
        };
        with_api(vec![server], |api, engine, _| {
            let (status, caps) = api.dispatch(engine, "GET", PROBE, "", AUTH, None);
            assert_eq!(status, "200 OK");
            assert_eq!(caps["operations"]["survivorInvestigate"], 1);

            let post = |body: Value| api.dispatch(engine, "POST", "/api/host/1/players/investigate", &body.to_string(), AUTH, None);

            // Wrong hostId -> 409 host_mismatch
            let (s, b) = post(json!({"hostId": "other-host", "eosId": EOS_ID}));
            assert_eq!(s, "409 Conflict", "{b}");
            assert_eq!(b["error"], "host_mismatch");

            // Invalid EOS ID -> 400 invalid_request
            let (s, b) = post(json!({"hostId": HOST_ID, "eosId": "not-an-eos-id"}));
            assert_eq!(s, "400 Bad Request", "{b}");
            assert_eq!(b["error"], "invalid_request");

            // Invalid scope -> 400
            let (s, b) = post(json!({"hostId": HOST_ID, "eosId": EOS_ID, "scope": "everywhere"}));
            assert_eq!(s, "400 Bad Request", "{b}");

            // Invalid incident timestamp -> 400
            let (s, b) = post(json!({"hostId": HOST_ID, "eosId": EOS_ID, "incidentTimeUtc": "not-a-date"}));
            assert_eq!(s, "400 Bad Request", "{b}");

            // Unknown profile ID -> 404
            let (s, b) = post(json!({"hostId": HOST_ID, "eosId": EOS_ID, "sourceProfileId": "missing"}));
            assert_eq!(s, "404 Not Found", "{b}");

            // Unknown path field rejected -> 400
            let (s, b) = post(json!({"hostId": HOST_ID, "eosId": EOS_ID, "path": "/etc/passwd"}));
            assert_eq!(s, "400 Bad Request", "{b}");
        });
    }

    #[test]
    fn hidden_backup_claim_prevents_untagged_attribution_and_destination_selects_the_cluster() {
        let root = own_dir("host-o10-hidden-player-backup");
        let make = |id: &str, map: &str, cluster: &str| Server {
            endpoint: id.into(),
            name: id.into(),
            map: map.into(),
            cluster_id: cluster.into(),
            folder: root.join(id).to_string_lossy().into_owned(),
            backup_dir: root.join("shared").to_string_lossy().into_owned(),
            extra_args: "?AltSaveDirectoryName=Transfer".into(),
            tool_access: (crate::config::TOOL_ACCESS.len() - 1) as u8,
            ..Server::default()
        };
        let dest = make("dest", "TheIsland_WP", "alpha");
        let mut hidden = make("hidden-owner", "Ragnarok_WP", "alpha");
        hidden.tool_access = 0;
        let mut sidebar = make("sidebar", "ScorchedEarth_WP", "beta");
        sidebar.extra_args.clear();
        let mut other = make("sibling", "Aberration_WP", "alpha");
        other.extra_args.clear();
        assert_eq!(dest.backups_dir(), hidden.backups_dir());
        assert_ne!(dest.backups_dir(), other.backups_dir());
        let folder = dest.backups_dir().join(PLAYER_FOLDER);
        let profile = format!("{EOS_ID}.arkprofile");
        for (minute, owner) in [(0, None), (1, Some("dest")), (2, Some("hidden-owner"))] {
            let at = Local.with_ymd_and_hms(2026, 11, 24, 14, minute, 0).unwrap();
            let zip = folder.join(backup::player_zip_name("disconnect", at, "Rex", EOS_ID));
            write_zip(&zip, owner, &[(&profile, b"player")]);
        }
        write_zip(
            &hidden.backups_dir().join("Ragnarok_WP_24.11.2026_14.03.00.zip"),
            Some("hidden-owner"),
            &[(&profile, b"hidden"), ("1.arktribe", b"hidden")],
        );
        fs::create_dir_all(dest.saves_dir()).unwrap();
        fs::write(dest.saves_dir().join("TheIsland_WP.ark-wal"), b"pending").unwrap();
        with_api(vec![sidebar, dest, hidden, other], |api, engine, _| {
            let req = json!({
                "hostId": HOST_ID, "eosId": EOS_ID, "scope": "cluster",
                "destinationProfileId": "dest", "anchorProfileId": "sidebar"
            });
            let (status, body) = api.dispatch_authenticated(
                engine,
                "POST",
                "/api/host/1/players/investigate",
                &req.to_string(),
                Authentication::Legacy(AUTH),
                None,
            );
            assert_eq!(status, "200 OK", "{body}");
            assert_eq!(body["profilesChecked"], 2, "{body}");
            assert_eq!(body["archivesInspected"], 2, "{body}");
            assert_eq!(body["tribeFilesSeen"], 0, "{body}");
            assert_eq!(body["candidates"].as_array().unwrap().len(), 1, "{body}");
            assert_eq!(body["uncertainLeads"].as_array().unwrap().len(), 1, "{body}");
            assert!(body["uncertainLeads"][0]["reason"]
                .as_str()
                .unwrap()
                .contains("ownership is uncertain"));
            assert!(body["readiness"]["blockers"]
                .as_array()
                .unwrap()
                .iter()
                .any(|b| b["title"] == "A save may not be finished"));
            let text = body.to_string();
            assert!(
                !text.contains("hidden-owner") && !text.contains("Ragnarok_WP") && !text.contains("sidebar"),
                "{text}"
            );
        });
    }

    #[test]
    fn truncated_scans_are_blocked_even_without_a_source_issue_or_timeout() {
        let blockers = assess_readiness(EOS_ID, &[], None, None, &[], &[], &[], &[], 0, false, true);
        assert!(blockers.iter().any(|b| b.title == "Incomplete check"));
        // A backup that can't be read is no limit.
        let blockers = assess_readiness(EOS_ID, &[], None, None, &[], &[], &[], &[], 1, false, true);
        let said: Vec<_> = blockers.iter().map(|b| b.title.as_str()).collect();
        assert!(
            said.contains(&"Some places couldn't be read") && !said.contains(&"Incomplete check"),
            "{said:?}"
        );
    }

    #[test]
    fn survivor_investigate_scans_read_only_without_leaking_paths_secrets_or_hidden_profiles() {
        let root = own_dir("host-o10-scan");
        let secret = "SuperSecretRconPass987";
        let mut island = Server {
            endpoint: "island".into(),
            name: "Island Main".into(),
            map: "TheIsland_WP".into(),
            cluster_id: "alpha".into(),
            cluster_dir: root.join("cluster-shared").to_string_lossy().into_owned(),
            folder: root.join("island").to_string_lossy().into_owned(),
            rcon_password: secret.into(),
            tool_access: (crate::config::TOOL_ACCESS.len() - 1) as u8,
            ..Server::default()
        };
        island.history = Arc::new(vec![HistoryEntry {
            name: format!("Rex {secret}"),
            profile: "SurvivorRex".into(),
            id: EOS_ID.into(),
            first_seen: "2026-11-20 10:00".into(),
            last_seen: "2026-11-24 14:15".into(),
            sessions: 5,
        }]);

        let hidden = Server {
            endpoint: "secret-map".into(),
            name: "Hidden Admin Map".into(),
            map: "Ragnarok_WP".into(),
            cluster_id: "alpha".into(),
            cluster_dir: root.join("cluster-shared").to_string_lossy().into_owned(),
            folder: root.join("hidden").to_string_lossy().into_owned(),
            tool_access: 0, // Hidden under tool_controls
            ..Server::default()
        };

        // Create live profile, transfer clue, verified world backup, foreign-owner backup, and hidden server profile.
        let island_saves = island.saves_dir();
        fs::create_dir_all(&island_saves).unwrap();
        let live_file = island_saves.join(format!("{EOS_ID}.arkprofile"));
        fs::write(&live_file, b"live-bytes").unwrap();

        let hidden_saves = hidden.saves_dir();
        fs::create_dir_all(&hidden_saves).unwrap();
        fs::write(hidden_saves.join(format!("{EOS_ID}.arkprofile")), b"hidden-live").unwrap();

        let cluster_dir = root.join("cluster-shared").join("clusters").join("alpha");
        fs::create_dir_all(&cluster_dir).unwrap();
        fs::write(cluster_dir.join(EOS_ID), b"transfer-bytes").unwrap();

        let world_zip = island.backups_dir().join("TheIsland_WP_24.11.2026_14.00.00.zip");
        write_zip(
            &world_zip,
            Some("island"),
            &[
                ("TheIsland_WP.ark", b"world"),
                (&format!("{EOS_ID}.arkprofile"), b"verified-profile"),
                (&format!("{OTHER_ID}.arkprofile"), b"other"),
            ],
        );

        let foreign_zip = island.backups_dir().join("TheIsland_WP_24.11.2026_14.10.00.zip");
        write_zip(
            &foreign_zip,
            Some("someone-else"),
            &[("TheIsland_WP.ark", b"world"), (&format!("{EOS_ID}.arkprofile"), b"foreign")],
        );

        with_api(vec![island, hidden], |api, engine, _| {
            // Legacy caller (`tool_controls = true`) must NOT see the hidden profile or address it.
            let hidden_req = json!({
                "hostId": HOST_ID,
                "eosId": EOS_ID,
                "sourceProfileId": "secret-map",
            });
            let (status, body) = api.dispatch_authenticated(
                engine,
                "POST",
                "/api/host/1/players/investigate",
                &hidden_req.to_string(),
                Authentication::Legacy(AUTH),
                None,
            );
            assert_eq!(status, "404 Not Found", "{body}");

            let req = json!({
                "hostId": HOST_ID,
                "eosId": EOS_ID,
                "sourceProfileId": "island",
                "scope": "all",
            });
            let (status, body) = api.dispatch_authenticated(
                engine,
                "POST",
                "/api/host/1/players/investigate",
                &req.to_string(),
                Authentication::Legacy(AUTH),
                None,
            );
            assert_eq!(status, "200 OK", "{body}");
            assert_eq!(body["profilesChecked"], 1, "hidden server excluded: {body}");
            assert_eq!(body["liveProfiles"].as_array().unwrap().len(), 1);
            assert_eq!(body["transferClues"].as_array().unwrap().len(), 1);
            assert_eq!(body["candidates"].as_array().unwrap().len(), 1);
            assert_eq!(body["uncertainLeads"].as_array().unwrap().len(), 1);
            assert_eq!(body["readiness"]["blocked"], true);

            // Response must NEVER leak raw host paths, secret values, or hidden server names.
            let serialized = body.to_string();
            let root_str = root.to_string_lossy();
            assert!(!serialized.contains(root_str.as_ref()), "raw host path leaked: {serialized}");
            assert!(!serialized.contains(secret), "secret leaked: {serialized}");
            assert!(!serialized.contains("Hidden Admin Map"), "hidden profile leaked: {serialized}");
            assert!(!serialized.contains("secret-map"), "hidden endpoint leaked: {serialized}");

            // Strictly read-only: disk untouched.
            assert_eq!(fs::read(&live_file).unwrap(), b"live-bytes");
        });
    }

    #[test]
    fn separate_backup_cannot_clear_unknown_saves_or_missing_install_and_cluster_bases() {
        let root = own_dir("host-survivor-coverage");
        let install = root.join("install");
        let cluster = root.join("transfer");
        let server = Server {
            endpoint: "island".into(),
            name: "Island".into(),
            map: "TheIsland_WP".into(),
            cluster_id: "alpha".into(),
            cluster_dir: cluster.to_string_lossy().into_owned(),
            folder: install.to_string_lossy().into_owned(),
            backup_dir: root.join("archives").to_string_lossy().into_owned(),
            tool_access: crate::config::CONTROL,
            ..Default::default()
        };
        write_zip(
            &server.backups_dir().join("TheIsland_WP_24.11.2026_14.00.00.zip"),
            Some("island"),
            &[("TheIsland_WP.ark", b"world"), (&format!("{EOS_ID}.arkprofile"), b"profile")],
        );
        let save_parent = server.saves_dir().parent().unwrap().to_owned();
        with_api(vec![server], |api, engine, _| {
            let check = |blocked: bool| {
                let request = json!({"hostId":HOST_ID,"eosId":EOS_ID,"scope":"all"});
                let (status, body) = api.dispatch(engine, "POST", "/api/host/1/players/investigate", &request.to_string(), AUTH, None);
                assert_eq!(status, "200 OK", "{body}");
                assert_eq!(body["candidates"].as_array().unwrap().len(), 1, "{body}");
                assert_eq!(body["truncated"], blocked, "{body}");
                assert_eq!(body["readiness"]["blocked"], blocked, "{body}");
                assert!(!body.to_string().contains("host-survivor-coverage"));
            };
            check(true);
            fs::create_dir_all(save_parent).unwrap();
            check(true);
            fs::create_dir_all(cluster.join("clusters")).unwrap();
            check(false);
            #[cfg(windows)]
            {
                let clusters = cluster.join("clusters");
                let target = root.join("unmounted");
                fs::rename(&clusters, &target).unwrap();
                assert!(crate::paths::junction(&clusters, &target));
                fs::remove_dir(&target).unwrap();
                check(true);
                fs::remove_dir(&clusters).unwrap();
                fs::create_dir(&clusters).unwrap();
                check(false);
            }
            engine.config().servers[0].extra_args = "-AltSaveDirectoryName=x".to_owned();
            check(true);
        });
    }

    #[test]
    fn survivor_investigate_verifies_profile_crc_and_rejects_corrupt_duplicates_symlinks_and_nested_entries() {
        let root = own_dir("host-o10-verify");
        let island = Server {
            endpoint: "island".into(),
            name: "Island Main".into(),
            map: "TheIsland_WP".into(),
            cluster_id: "alpha".into(),
            folder: root.join("island").to_string_lossy().into_owned(),
            tool_access: (crate::config::TOOL_ACCESS.len() - 1) as u8,
            ..Server::default()
        };
        let backups = island.backups_dir();
        fs::create_dir_all(&backups).unwrap();

        let profile_lower = format!("{EOS_ID}.arkprofile");
        let profile_upper = format!("{}.arkprofile", EOS_ID.to_ascii_uppercase());
        let stored = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);

        // 1. Valid world backup -> verified candidate with matching CRC-32.
        let valid_bytes = b"valid-survivor-profile-bytes";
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

        // 2. Corrupted .arkprofile bytes (valid ZIP directory, flipped payload byte -> CRC mismatch).
        let corrupt_zip = backups.join("TheIsland_WP_24.11.2026_14.01.00.zip");
        let corrupt_payload = b"corrupt-survivor-bytes-1234";
        backup::zip_of(
            &corrupt_zip,
            [
                ("TheIsland_WP.ark", b"world".as_slice()),
                (profile_lower.as_str(), corrupt_payload.as_slice()),
            ],
            Some("ArkServerHub backup v1 owner=island".into()),
            stored,
        );
        let mut raw = fs::read(&corrupt_zip).unwrap();
        let pos = raw.windows(corrupt_payload.len()).position(|w| w == corrupt_payload).unwrap();
        raw[pos] ^= 1;
        fs::write(&corrupt_zip, raw).unwrap();

        // 3. Exact duplicate entry names inside ZIP.
        let exact_dup_zip = backups.join("TheIsland_WP_24.11.2026_14.02.00.zip");
        backup::duplicate_profile_zip(&exact_dup_zip, &profile_lower);

        // 4. Case-colliding duplicate .arkprofile entries.
        let case_dup_zip = backups.join("TheIsland_WP_24.11.2026_14.03.00.zip");
        backup::zip_of(
            &case_dup_zip,
            [
                ("TheIsland_WP.ark", b"world".as_slice()),
                (profile_lower.as_str(), b"lower-copy".as_slice()),
                (profile_upper.as_str(), b"upper-copy".as_slice()),
            ],
            Some("ArkServerHub backup v1 owner=island".into()),
            stored,
        );

        // 5. Nested .arkprofile entry (not top-level -> uncertain lead only).
        let nested_zip = backups.join("TheIsland_WP_24.11.2026_14.04.00.zip");
        let nested_name = format!("SavedArks/{profile_lower}");
        backup::zip_of(
            &nested_zip,
            [
                ("TheIsland_WP.ark", b"world".as_slice()),
                (nested_name.as_str(), b"nested".as_slice()),
            ],
            Some("ArkServerHub backup v1 owner=island".into()),
            stored,
        );

        // 6. Symlink entry named <eos_id>.arkprofile inside ZIP.
        let symlink_zip = backups.join("TheIsland_WP_24.11.2026_14.05.00.zip");
        {
            use std::io::Write;
            let mut writer = zip::ZipWriter::new(File::create(&symlink_zip).unwrap());
            writer.set_comment("ArkServerHub backup v1 owner=island".to_string()).unwrap();
            writer.start_file("TheIsland_WP.ark", stored).unwrap();
            writer.write_all(b"world").unwrap();
            writer.add_symlink(&profile_lower, "../outside", stored).unwrap();
            writer.finish().unwrap();
        }

        // 7. Player backup with corrupted CRC -> uncertain lead + unreadable archive.
        let player_dir = backups.join(PLAYER_FOLDER);
        fs::create_dir_all(&player_dir).unwrap();
        let at = Local.with_ymd_and_hms(2026, 11, 24, 14, 6, 0).unwrap();
        let bad_player_zip = player_dir.join(backup::player_zip_name("disconnect", at, "Rex", EOS_ID));
        let player_payload = b"player-corrupt-payload-9999";
        backup::zip_of(&bad_player_zip, [(profile_lower.as_str(), player_payload.as_slice())], None, stored);
        let mut p_raw = fs::read(&bad_player_zip).unwrap();
        let p_pos = p_raw.windows(player_payload.len()).position(|w| w == player_payload).unwrap();
        p_raw[p_pos] ^= 1;
        fs::write(&bad_player_zip, p_raw).unwrap();

        with_api(vec![island], |api, engine, _| {
            let req = json!({
                "hostId": HOST_ID,
                "eosId": EOS_ID,
                "sourceProfileId": "island",
                "scope": "all",
            });
            let (status, body) = api.dispatch(engine, "POST", "/api/host/1/players/investigate", &req.to_string(), AUTH, None);
            assert_eq!(status, "200 OK", "{body}");

            let candidates = body["candidates"].as_array().unwrap();
            assert_eq!(
                candidates.len(),
                1,
                "only the valid CRC-checked world archive may be verified: {body}"
            );
            assert_eq!(candidates[0]["archiveName"], "TheIsland_WP_24.11.2026_14.00.00.zip");
            assert_eq!(candidates[0]["profileCrc32"], expected_crc);

            // Both CRC failures, both duplicate archives and the symlink are unreadable.
            assert_eq!(body["unreadableArchives"], 5, "{body}");
            assert_eq!(body["truncated"], true, "{body}");
            assert_eq!(body["readiness"]["blocked"], true, "{body}");

            let leads = body["uncertainLeads"].as_array().unwrap();
            assert_eq!(
                leads.len(),
                6,
                "every rejected archive/entry should appear as an uncertain lead: {body}"
            );
            let reasons: Vec<&str> = leads.iter().filter_map(|l| l["reason"].as_str()).collect();
            assert!(reasons.iter().any(|r| r.contains("CRC")), "{reasons:?}");
            assert!(reasons.iter().any(|r| r.contains("duplicate file names")), "{reasons:?}");
            assert!(reasons.iter().any(|r| r.contains("case-colliding")), "{reasons:?}");
            assert!(reasons.iter().any(|r| r.contains("Nested .arkprofile")), "{reasons:?}");
            assert!(reasons.iter().any(|r| r.contains("not a regular file")), "{reasons:?}");
        });
    }

    #[test]
    fn profile_verification_bounds_size_and_compression_expansion() {
        let root = own_dir("host-o10-bounds");
        let profile = format!("{EOS_ID}.arkprofile");
        let bak = format!("{EOS_ID}.profilebak");

        // Oversized entry rejected by max_profile_bytes cap.
        let big_zip = root.join("big.zip");
        backup::zip_of(
            &big_zip,
            [(profile.as_str(), vec![b'A'; 4096])],
            Some("ArkServerHub backup v1 owner=island".into()),
            zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
        );
        let inspected = inspect_zip_profile_with_bounds(
            &big_zip,
            &HashSet::new(),
            &profile,
            &bak,
            EOS_ID,
            1024,
            1024 * 1024,
            1_000,
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap()
        .unwrap();
        assert!(inspected.truncated);
        assert!(inspected.archive_unreadable);
        assert!(matches!(
            inspected.profile,
            ExactProfileStatus::Unverified { ref reason, .. } if reason.contains("bounded verification limit")
        ));

        // Highly compressible entry rejected by expansion ratio cap.
        let bomb_zip = root.join("bomb.zip");
        backup::zip_of(
            &bomb_zip,
            [(profile.as_str(), vec![0u8; 16_384])],
            Some("ArkServerHub backup v1 owner=island".into()),
            zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated),
        );
        let inspected = inspect_zip_profile_with_bounds(
            &bomb_zip,
            &HashSet::new(),
            &profile,
            &bak,
            EOS_ID,
            64 * 1024,
            1024,
            10,
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap()
        .unwrap();
        assert!(inspected.truncated);
        assert!(inspected.archive_unreadable);
        assert!(matches!(
            inspected.profile,
            ExactProfileStatus::Unverified { ref reason, .. } if reason.contains("expansion limits")
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn survivor_investigate_requires_read_permission_on_linux() {
        use crate::host::{
            api::operators::{self, Set},
            Clock,
        };
        let server = Server {
            name: "Island".into(),
            endpoint: "island".into(),
            map: "TheIsland_WP".into(),
            ..Server::default()
        };
        with_api(vec![server], |api, engine, clock| {
            let dir = crate::engine::lock(&api.state).dir.clone();
            let now = chrono::Utc.timestamp_millis_opt(clock.now_ms()).unwrap();
            let (_, no_read_tok) = operators::mint(&dir, "op-only".into(), vec![Set::Operate], 1, "op".into(), now).unwrap();
            let no_read = operators::authenticate(&dir, Some(&format!("Bearer {no_read_tok}")), now).unwrap();
            let (_, read_tok) = operators::mint(&dir, "reader".into(), vec![Set::Read], 1, "rd".into(), now).unwrap();
            let reader = operators::authenticate(&dir, Some(&format!("Bearer {read_tok}")), now).unwrap();

            let body = json!({"hostId": HOST_ID, "eosId": EOS_ID}).to_string();
            let (s, _) = api.dispatch_authenticated(
                engine,
                "POST",
                "/api/host/1/players/investigate",
                &body,
                Authentication::Operator(&no_read),
                None,
            );
            assert_eq!(s, "403 Forbidden");

            let (s, reply) = api.dispatch_authenticated(
                engine,
                "POST",
                "/api/host/1/players/investigate",
                &body,
                Authentication::Operator(&reader),
                None,
            );
            assert_eq!(s, "200 OK", "{reply}");
            assert_eq!(reply["eosId"], EOS_ID);
        });
    }

    #[test]
    fn missing_ancestors_and_unreadable_siblings_block_host_readiness_while_preserving_absent_leaves() {
        let root = own_dir("host-r5-ancestors-siblings");
        let cluster = root.join("cluster");
        let island_install = root.join("island");
        let rag_install = root.join("rag");
        let island_backup_base = root.join("island-backups");
        let rag_backup_base = root.join("rag-backups");
        for dir in [&cluster, &island_install, &rag_install, &island_backup_base, &rag_backup_base] {
            fs::create_dir_all(dir).unwrap();
        }
        let island = Server {
            endpoint: "island".into(),
            name: "Island".into(),
            map: "TheIsland_WP".into(),
            cluster_id: "alpha".into(),
            cluster_dir: cluster.to_string_lossy().into_owned(),
            folder: island_install.to_string_lossy().into_owned(),
            backup_dir: island_backup_base.to_string_lossy().into_owned(),
            tool_access: crate::config::CONTROL,
            ..Default::default()
        };
        let rag = Server {
            endpoint: "rag".into(),
            name: "Ragnarok".into(),
            map: "Ragnarok_WP".into(),
            cluster_id: "alpha".into(),
            cluster_dir: cluster.to_string_lossy().into_owned(),
            folder: rag_install.to_string_lossy().into_owned(),
            backup_dir: rag_backup_base.to_string_lossy().into_owned(),
            tool_access: crate::config::CONTROL,
            ..Default::default()
        };
        let island_backups = island.backups_dir();
        write_zip(
            &island_backups.join("TheIsland_WP_24.11.2026_14.00.00.zip"),
            Some("island"),
            &[("TheIsland_WP.ark", b"world"), (&format!("{EOS_ID}.arkprofile"), b"profile")],
        );

        with_api(vec![island, rag], |api, engine, _| {
            let check = |blocked: bool| {
                let req = json!({"hostId": HOST_ID, "eosId": EOS_ID, "scope": "all"});
                let (status, body) = api.dispatch(engine, "POST", "/api/host/1/players/investigate", &req.to_string(), AUTH, None);
                assert_eq!(status, "200 OK", "{body}");
                assert_eq!(body["candidates"].as_array().unwrap().len(), 1, "{body}");
                assert_eq!(body["truncated"], blocked, "{body}");
                assert_eq!(body["readiness"]["blocked"], blocked, "{body}");
                assert!(
                    !body.to_string().contains("host-r5-ancestors-siblings"),
                    "raw host path leaked: {body}"
                );
            };

            // Absent normal leaves under valid install, cluster and backup bases stay ready.
            check(false);

            // Missing sibling backup base blocks readiness until restored.
            fs::remove_dir(&rag_backup_base).unwrap();
            check(true);
            fs::create_dir(&rag_backup_base).unwrap();
            check(false);

            // Regular file standing in for an intermediate ancestor below a valid install blocks readiness.
            let rag_game = rag_install.join("ShooterGame");
            fs::create_dir_all(&rag_game).unwrap();
            let rag_saved = rag_game.join("Saved");
            fs::write(&rag_saved, b"not-a-dir").unwrap();
            check(true);
            fs::remove_file(&rag_saved).unwrap();
            check(false);

            // Regular file standing in for PlayerProfile or a 0-byte sibling archive blocks readiness.
            let bad_player_dir = island_backups.join(PLAYER_FOLDER);
            fs::write(&bad_player_dir, b"not-a-dir").unwrap();
            check(true);
            fs::remove_file(&bad_player_dir).unwrap();
            check(false);

            let empty_sibling_zip = island_backups.join("TheIsland_WP_24.11.2026_14.05.00.zip");
            fs::write(&empty_sibling_zip, b"").unwrap();
            check(true);
            fs::remove_file(&empty_sibling_zip).unwrap();
            check(false);

            // Invalid cluster ID (configured or via launch override) cannot silently bypass cluster transfer scanning.
            engine.config().servers[1].cluster_id = "../bad".into();
            check(true);
            engine.config().servers[1].cluster_id = "alpha".into();
            check(false);
            engine.config().servers[1].extra_args = "-clusterID=../bad".into();
            check(true);
            engine.config().servers[1].extra_args.clear();
            check(false);
        });
    }

    #[cfg(windows)]
    #[test]
    fn windows_junctions_below_install_cluster_and_backup_bases_block_host_readiness() {
        let root = own_dir("host-r5-junctions");
        let install = root.join("install");
        let cluster = root.join("transfer");
        let backup_base = root.join("archives");
        fs::create_dir_all(install.join("ShooterGame")).unwrap();
        fs::create_dir_all(&cluster).unwrap();
        fs::create_dir_all(&backup_base).unwrap();

        let server = Server {
            endpoint: "island".into(),
            name: "Island".into(),
            map: "TheIsland_WP".into(),
            cluster_id: "alpha".into(),
            cluster_dir: cluster.to_string_lossy().into_owned(),
            folder: install.to_string_lossy().into_owned(),
            backup_dir: backup_base.to_string_lossy().into_owned(),
            tool_access: crate::config::CONTROL,
            ..Default::default()
        };
        let backups = server.backups_dir();
        write_zip(
            &backups.join("TheIsland_WP_24.11.2026_14.00.00.zip"),
            Some("island"),
            &[("TheIsland_WP.ark", b"world"), (&format!("{EOS_ID}.arkprofile"), b"profile")],
        );

        with_api(vec![server], |api, engine, _| {
            let check = |blocked: bool, expect_symlink: bool| {
                let req = json!({"hostId": HOST_ID, "eosId": EOS_ID, "scope": "all"});
                let (status, body) = api.dispatch(engine, "POST", "/api/host/1/players/investigate", &req.to_string(), AUTH, None);
                assert_eq!(status, "200 OK", "{body}");
                assert_eq!(body["candidates"].as_array().unwrap().len(), 1, "{body}");
                assert_eq!(body["truncated"], blocked, "{body}");
                assert_eq!(body["readiness"]["blocked"], blocked, "{body}");
                if expect_symlink {
                    assert!(
                        body["issues"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|issue| issue["kind"] == "symlink_skipped"),
                        "expected symlink_skipped issue: {body}"
                    );
                }
                assert!(!body.to_string().contains("host-r5-junctions"), "raw host path leaked: {body}");
            };

            check(false, false);

            // Live and dangling junction below a valid install base.
            let saved_target = root.join("redirect-saved");
            fs::create_dir_all(saved_target.join("SavedArks").join("TheIsland_WP")).unwrap();
            let saved_link = install.join("ShooterGame").join("Saved");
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
            let player_link = backups.join(PLAYER_FOLDER);
            assert!(crate::paths::junction(&player_link, &player_target));
            fs::remove_dir_all(&player_target).unwrap();
            check(true, true);
            fs::remove_dir(&player_link).unwrap();
            check(false, false);
        });
    }
}
