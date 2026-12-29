//! O6 global player search across local or connected-host server profiles.
//!
//! Keeps an in-memory, per-endpoint generation-tracked index built from authorized
//! `HistoryEntry` records and live player readings. Never persists search terms,
//! never queries Epic to enrich results, and never substitutes local files for a remote host.

use crate::banlist::valid_id;
use crate::config::{HistoryEntry, Server};
use crate::engine::{Live, State};
use crate::logwatch::Player;
use crate::ui::theme::{
    banner, both_ways, busy_line, card, card_title, entry_row, map_name, moment_text, pill, plural, scale, search_field, spoken, styled,
    when_text, Look, GOOD, LINK, MUTED, TEXT, WARN,
};
use chrono::{DateTime, Duration as ChronoDuration, Local, NaiveDateTime};
use eframe::egui::{self, RichText, Ui};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Wait briefly while the operator types before re-running the search.
pub(super) const DEBOUNCE: Duration = Duration::from_millis(120);
/// Page size for global results so large player lists stay responsive without hiding omissions.
pub(super) const PAGE_SIZE: usize = 50;

/// Freshness state of a server's live online reading.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::ui) enum OnlineReading {
    /// Server is running with a verified, connected console.
    Live,
    /// Server is stopped or performing maintenance and has no live players.
    Stopped,
    /// Running or transitional server whose live player list cannot be trusted as complete.
    Incomplete(String),
}

impl OnlineReading {
    pub(in crate::ui) fn is_incomplete(&self) -> bool {
        matches!(self, Self::Incomplete(_))
    }

    pub(super) fn from_live(live: Option<&Live>) -> Self {
        let Some(live) = live else {
            return Self::Incomplete("Server status unavailable".into());
        };
        match live.state {
            State::Stopped | State::Updating | State::Installing | State::Busy => Self::Stopped,
            State::Starting => Self::Incomplete("Server is still starting".into()),
            State::Stopping => Self::Incomplete("Server is stopping".into()),
            State::Running => {
                if let Some(binds) = live.active_binds() {
                    if !binds.rcon_enabled {
                        return Self::Incomplete("Console access is off for this run".into());
                    }
                    if binds.guessed {
                        return Self::Incomplete("Console address could not be verified".into());
                    }
                }
                if live.console_down {
                    Self::Incomplete("Console is disconnected".into())
                } else if !live.has_fresh_roster() {
                    Self::Incomplete("Waiting for a complete, current player list".into())
                } else {
                    Self::Live
                }
            }
        }
    }
}

/// Resolved cluster membership for a server profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::ui) enum ClusterMembership {
    /// Confirmed member of the named cluster.
    Cluster(String),
    /// Confirmed unclustered (no active `-clusterID`).
    Unclustered,
    /// Cluster membership could not be confirmed (for example an older host before opening
    /// the profile, or a running server whose launch arguments could not be verified).
    Unknown,
}

impl ClusterMembership {
    pub(in crate::ui) fn from_id(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            Self::Unclustered
        } else {
            Self::Cluster(trimmed.to_owned())
        }
    }
}

fn active_local_membership(server: &Server, live: Option<&Live>) -> (Option<String>, ClusterMembership) {
    if let Some(entry) = live.filter(|e| matches!(e.state, State::Starting | State::Running | State::Stopping)) {
        if let Some(active) = crate::engine::active_data_profile(server, entry).ok().flatten() {
            let map = (!active.map.trim().is_empty()).then_some(active.map);
            return (map, ClusterMembership::from_id(&active.cluster_id));
        }
        if let Some(binds) = entry.active_binds() {
            if binds.guessed {
                return (None, ClusterMembership::Unknown);
            }
            let map = crate::launch::file_options(&entry.applied_line)
                .map(|(map, _)| map)
                .filter(|map| !map.trim().is_empty());
            let cluster = crate::launch::cluster_place_of(binds.clone(), server).0;
            return (map, ClusterMembership::from_id(&cluster));
        }
        return (None, ClusterMembership::Unknown);
    }
    let cluster = crate::launch::cluster_place(server).0;
    (None, ClusterMembership::from_id(&cluster))
}

/// Immutable per-profile snapshot captured under short engine locks or from host API reads.
#[derive(Clone)]
pub(in crate::ui) struct ProfileSnapshot {
    pub(in crate::ui) endpoint: String,
    pub(in crate::ui) server_name: String,
    pub(in crate::ui) map: String,
    pub(in crate::ui) cluster: ClusterMembership,
    pub(in crate::ui) history: Arc<Vec<HistoryEntry>>,
    pub(in crate::ui) online_players: Vec<Player>,
    pub(in crate::ui) reading: OnlineReading,
    pub(in crate::ui) observed_at: DateTime<Local>,
}

impl ProfileSnapshot {
    pub(super) fn capture_all(servers: &[Server], live: &[Live], now: DateTime<Local>) -> Vec<Self> {
        servers
            .iter()
            .enumerate()
            .map(|(i, server)| {
                let entry = live.get(i);
                let reading = OnlineReading::from_live(entry);
                let online_players = entry
                    .filter(|_| reading == OnlineReading::Live)
                    .map(|l| l.players.clone())
                    .unwrap_or_default();
                let (active_map, cluster) = active_local_membership(server, entry);
                Self {
                    endpoint: server.endpoint.clone(),
                    server_name: server.name.clone(),
                    map: active_map.unwrap_or_else(|| server.map.clone()),
                    cluster,
                    history: Arc::clone(&server.history),
                    online_players,
                    reading,
                    observed_at: now,
                }
            })
            .collect()
    }

    fn fingerprint(&self) -> EndpointFingerprint {
        let online_hash = online_fingerprint(&self.online_players);
        EndpointFingerprint {
            server_name: self.server_name.clone(),
            map: self.map.clone(),
            cluster: self.cluster.clone(),
            history_len: self.history.len(),
            reading: self.reading.clone(),
            online_len: self.online_players.len(),
            online_hash,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct EndpointFingerprint {
    server_name: String,
    map: String,
    cluster: ClusterMembership,
    history_len: usize,
    reading: OnlineReading,
    online_len: usize,
    online_hash: u64,
}

fn online_fingerprint(players: &[Player]) -> u64 {
    // Simple deterministic FNV-1a over live player entries so live roster changes invalidate only this endpoint.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    };
    for p in players {
        feed(p.id.as_bytes());
        feed(p.name.as_bytes());
        feed(p.profile.as_bytes());
    }
    hash
}

/// Durable grouping key for a player in the global index.
///
/// Only validated 32-character hex EOS IDs merge across maps. Unresolved or invalid IDs stay
/// strictly scoped to their originating server endpoint so unrelated players are never merged.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum PlayerKey {
    Verified(String),
    Unresolved { endpoint: String, raw_id: String, name: String },
}

impl PlayerKey {
    pub(super) fn verified_id(&self) -> Option<&str> {
        match self {
            Self::Verified(id) => Some(id.as_str()),
            Self::Unresolved { .. } => None,
        }
    }
}

/// One server's evidence for a player. Session counts are always kept per map.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct MapSighting {
    pub(super) endpoint: String,
    pub(super) server_name: String,
    pub(super) map: String,
    pub(super) cluster: ClusterMembership,
    pub(super) account_name: String,
    pub(super) survivor_name: String,
    pub(super) sessions: u32,
    pub(super) first_seen: String,
    pub(super) first_seen_dt: Option<NaiveDateTime>,
    pub(super) last_seen: String,
    pub(super) last_seen_dt: Option<NaiveDateTime>,
    pub(super) online_now: bool,
    pub(super) reading: OnlineReading,
}

/// Aggregate online status with explicit distinction between confirmed offline and incomplete coverage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum GlobalOnlineStatus {
    Online { stale_only: bool },
    OfflineConfirmed,
    OfflineUnconfirmed { incomplete_sources: usize },
}

/// A grouped player record in the global in-memory index.
#[derive(Clone, Debug)]
pub(super) struct GlobalPlayer {
    pub(super) key: PlayerKey,
    pub(super) display_id: String,
    pub(super) primary_name: String,
    pub(super) account_names: Vec<String>,
    pub(super) survivor_names: Vec<String>,
    pub(super) sightings: Vec<MapSighting>,
    pub(super) status: GlobalOnlineStatus,
    pub(super) latest_seen: Option<NaiveDateTime>,
    pub(super) latest_seen_text: String,
    // Pre-lowercased fields for fast repeated sorting and filtering.
    primary_name_lower: String,
    id_lower: String,
    account_lower: Vec<String>,
    survivor_lower: Vec<String>,
}

impl GlobalPlayer {
    pub(super) fn verified_id(&self) -> Option<&str> {
        self.key.verified_id()
    }

    pub(super) fn is_online(&self) -> bool {
        matches!(self.status, GlobalOnlineStatus::Online { stale_only: false })
    }
}

/// Summary of how complete the online readings are across all indexed local servers.
#[derive(Clone, Debug, Default)]
pub(super) struct IndexCoverage {
    pub(super) total_servers: usize,
    pub(super) live_servers: usize,
    pub(super) stopped_servers: usize,
    pub(super) incomplete_servers: Vec<(String, String)>,
    pub(super) observed_at: Option<DateTime<Local>>,
    pub(super) clusters: Vec<String>,
    pub(super) maps: Vec<String>,
    pub(super) has_unclustered: bool,
    pub(super) unknown_cluster_servers: Vec<String>,
}

/// Cached per-endpoint bucket rebuilt only when that server's history `Arc` or live readings change.
/// Keeping the `Arc` ensures `Arc::make_mut` on `Server::history` allocates a fresh copy rather than
/// mutating in place at the same address.
struct EndpointBucket {
    history: Arc<Vec<HistoryEntry>>,
    fingerprint: EndpointFingerprint,
    generation: u64,
    sightings: Vec<(PlayerKey, String, MapSighting)>,
}

/// In-memory cross-profile player index with per-endpoint generation tracking.
#[derive(Default)]
pub(super) struct GlobalPlayerIndex {
    buckets: HashMap<String, EndpointBucket>,
    endpoint_order: Vec<String>,
    next_generation: u64,
    record_by_key: HashMap<PlayerKey, usize>,
    pub(super) records: Vec<GlobalPlayer>,
    pub(super) coverage: IndexCoverage,
    pub(super) revision: u64,
}

impl GlobalPlayerIndex {
    /// Synchronizes the index with the latest local server snapshots, rebuilding only
    /// endpoints whose history or live readings changed. Returns true if the index changed.
    pub(super) fn sync(&mut self, snapshots: &[ProfileSnapshot]) -> bool {
        let mut changed = false;
        let current_endpoints: Vec<String> = snapshots.iter().map(|s| s.endpoint.clone()).collect();
        let current_set: HashSet<&str> = current_endpoints.iter().map(String::as_str).collect();

        let before_len = self.buckets.len();
        self.buckets.retain(|ep, _| current_set.contains(ep.as_str()));
        if self.buckets.len() != before_len || self.endpoint_order != current_endpoints {
            changed = true;
        }
        self.endpoint_order = current_endpoints;

        for snap in snapshots {
            let fp = snap.fingerprint();
            let needs_rebuild = self
                .buckets
                .get(&snap.endpoint)
                .is_none_or(|bucket| !Arc::ptr_eq(&bucket.history, &snap.history) || bucket.fingerprint != fp);
            if needs_rebuild {
                self.next_generation = self.next_generation.wrapping_add(1);
                let sightings = build_endpoint_sightings(snap);
                self.buckets.insert(
                    snap.endpoint.clone(),
                    EndpointBucket {
                        history: Arc::clone(&snap.history),
                        fingerprint: fp,
                        generation: self.next_generation,
                        sightings,
                    },
                );
                changed = true;
            }
        }

        if changed || (snapshots.is_empty() && self.coverage.total_servers != 0) {
            self.rebuild_merged(snapshots);
            let gen_sum = self.buckets.values().fold(0u64, |acc, b| acc.wrapping_add(b.generation));
            self.revision = self.revision.wrapping_add(1).wrapping_add(u64::from(gen_sum == 0));
            true
        } else {
            false
        }
    }

    pub(super) fn clear(&mut self) {
        self.buckets.clear();
        self.endpoint_order.clear();
        self.record_by_key.clear();
        self.records.clear();
        self.coverage = IndexCoverage::default();
        self.revision = self.revision.wrapping_add(1);
    }

    pub(super) fn get_by_key(&self, key: &PlayerKey) -> Option<&GlobalPlayer> {
        self.record_by_key.get(key).and_then(|&idx| self.records.get(idx))
    }

    #[cfg(test)]
    pub(super) fn endpoint_generation(&self, endpoint: &str) -> Option<u64> {
        self.buckets.get(endpoint).map(|b| b.generation)
    }

    fn rebuild_merged(&mut self, snapshots: &[ProfileSnapshot]) {
        let mut coverage = IndexCoverage {
            total_servers: snapshots.len(),
            observed_at: snapshots.first().map(|s| s.observed_at),
            ..IndexCoverage::default()
        };
        let mut clusters = BTreeSet::new();
        let mut maps = BTreeSet::new();
        for snap in snapshots {
            match &snap.cluster {
                ClusterMembership::Cluster(id) => {
                    clusters.insert(id.clone());
                }
                ClusterMembership::Unclustered => {
                    coverage.has_unclustered = true;
                }
                ClusterMembership::Unknown => {
                    coverage.unknown_cluster_servers.push(snap.server_name.clone());
                }
            }
            if !snap.map.trim().is_empty() {
                maps.insert(snap.map.clone());
            }
            match &snap.reading {
                OnlineReading::Live => coverage.live_servers += 1,
                OnlineReading::Stopped => coverage.stopped_servers += 1,
                OnlineReading::Incomplete(reason) => {
                    coverage.incomplete_servers.push((snap.server_name.clone(), reason.clone()));
                }
            }
        }
        coverage.clusters = clusters.into_iter().collect();
        coverage.maps = maps.into_iter().collect();

        let incomplete_count = coverage.incomplete_servers.len();
        let mut grouped: HashMap<PlayerKey, (String, Vec<MapSighting>)> = HashMap::new();
        for ep in &self.endpoint_order {
            let Some(bucket) = self.buckets.get(ep) else { continue };
            for (key, display_id, sighting) in &bucket.sightings {
                let entry = grouped.entry(key.clone()).or_insert_with(|| (display_id.clone(), Vec::new()));
                entry.1.push(sighting.clone());
            }
        }

        let mut records = Vec::with_capacity(grouped.len());
        for (key, (display_id, mut sightings)) in grouped {
            // Most recently active/seen map first so primary names follow freshest sighting.
            sightings.sort_by(|a, b| {
                b.online_now
                    .cmp(&a.online_now)
                    .then_with(|| b.last_seen_dt.cmp(&a.last_seen_dt))
                    .then_with(|| a.server_name.to_lowercase().cmp(&b.server_name.to_lowercase()))
                    .then_with(|| a.endpoint.cmp(&b.endpoint))
            });

            let mut account_names = Vec::new();
            let mut account_lower = Vec::new();
            let mut survivor_names = Vec::new();
            let mut survivor_lower = Vec::new();
            for s in &sightings {
                push_unique_ci(&mut account_names, &mut account_lower, &s.account_name);
                push_unique_ci(&mut survivor_names, &mut survivor_lower, &s.survivor_name);
            }

            let primary_name = account_names
                .first()
                .or_else(|| survivor_names.first())
                .cloned()
                .unwrap_or_else(|| display_id.clone());

            let any_live_online = sightings.iter().any(|s| s.online_now && !s.reading.is_incomplete());
            let any_stale_online = sightings.iter().any(|s| s.online_now && s.reading.is_incomplete());
            let status = if any_live_online {
                GlobalOnlineStatus::Online { stale_only: false }
            } else if any_stale_online {
                GlobalOnlineStatus::Online { stale_only: true }
            } else if incomplete_count > 0 {
                GlobalOnlineStatus::OfflineUnconfirmed {
                    incomplete_sources: incomplete_count,
                }
            } else {
                GlobalOnlineStatus::OfflineConfirmed
            };

            let latest_seen = sightings.iter().filter_map(|s| s.last_seen_dt).max();
            let latest_seen_text = match latest_seen {
                Some(dt) => moment_text(dt),
                None => sightings
                    .iter()
                    .find(|s| !s.last_seen.trim().is_empty())
                    .map(|s| s.last_seen.clone())
                    .unwrap_or_else(|| "Unknown".into()),
            };

            let primary_name_lower = primary_name.to_lowercase();
            let id_lower = display_id.to_lowercase();
            records.push(GlobalPlayer {
                key,
                display_id,
                primary_name,
                account_names,
                survivor_names,
                sightings,
                status,
                latest_seen,
                latest_seen_text,
                primary_name_lower,
                id_lower,
                account_lower,
                survivor_lower,
            });
        }

        records.sort_by(|a, b| {
            b.is_online()
                .cmp(&a.is_online())
                .then_with(|| b.latest_seen.cmp(&a.latest_seen))
                .then_with(|| a.primary_name_lower.cmp(&b.primary_name_lower))
                .then_with(|| a.id_lower.cmp(&b.id_lower))
        });

        let mut record_by_key = HashMap::with_capacity(records.len());
        for (idx, record) in records.iter().enumerate() {
            record_by_key.insert(record.key.clone(), idx);
        }

        self.record_by_key = record_by_key;
        self.records = records;
        self.coverage = coverage;
    }
}

fn push_unique_ci(names: &mut Vec<String>, lower: &mut Vec<String>, candidate: &str) {
    let trimmed = candidate.trim();
    if trimmed.is_empty() {
        return;
    }
    let low = trimmed.to_lowercase();
    if !lower.iter().any(|existing| existing == &low) {
        names.push(trimmed.to_string());
        lower.push(low);
    }
}

fn parse_seen(text: &str) -> Option<NaiveDateTime> {
    let trimmed = text.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Local).naive_local());
    }
    NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M").ok()
}

fn build_endpoint_sightings(snap: &ProfileSnapshot) -> Vec<(PlayerKey, String, MapSighting)> {
    // Map per-player within this single endpoint first so online reading merges onto its matching history row.
    let mut by_key: HashMap<PlayerKey, (String, MapSighting)> = HashMap::new();

    for entry in snap.history.iter() {
        let raw_id = entry.id.trim();
        let (key, display_id) = key_for_endpoint(&snap.endpoint, raw_id, entry.name.trim(), entry.profile.trim());
        let first_dt = parse_seen(&entry.first_seen);
        let last_dt = parse_seen(&entry.last_seen);
        let sighting = MapSighting {
            endpoint: snap.endpoint.clone(),
            server_name: snap.server_name.clone(),
            map: snap.map.clone(),
            cluster: snap.cluster.clone(),
            account_name: entry.name.trim().to_string(),
            survivor_name: entry.profile.trim().to_string(),
            sessions: entry.sessions,
            first_seen: entry.first_seen.clone(),
            first_seen_dt: first_dt,
            last_seen: entry.last_seen.clone(),
            last_seen_dt: last_dt,
            online_now: false,
            reading: snap.reading.clone(),
        };
        by_key
            .entry(key)
            .and_modify(|(_, existing)| {
                if existing.account_name.is_empty() && !sighting.account_name.is_empty() {
                    existing.account_name.clone_from(&sighting.account_name);
                }
                if existing.survivor_name.is_empty() && !sighting.survivor_name.is_empty() {
                    existing.survivor_name.clone_from(&sighting.survivor_name);
                }
                existing.sessions = existing.sessions.saturating_add(sighting.sessions);
                if sighting.first_seen_dt.is_some() && (existing.first_seen_dt.is_none() || sighting.first_seen_dt < existing.first_seen_dt)
                {
                    existing.first_seen_dt = sighting.first_seen_dt;
                    existing.first_seen.clone_from(&sighting.first_seen);
                }
                if sighting.last_seen_dt.is_some() && (existing.last_seen_dt.is_none() || sighting.last_seen_dt > existing.last_seen_dt) {
                    existing.last_seen_dt = sighting.last_seen_dt;
                    existing.last_seen.clone_from(&sighting.last_seen);
                }
            })
            .or_insert((display_id, sighting));
    }

    let now_naive = snap.observed_at.naive_local();
    // Partial rosters retain older names. A new response is not a new sighting.
    let observed = (!snap.reading.is_incomplete()).then_some(now_naive);
    let now_text = observed.map(|at| at.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default();
    for player in &snap.online_players {
        let raw_id = player.id.trim();
        let (key, display_id) = key_for_endpoint(&snap.endpoint, raw_id, player.name.trim(), player.profile.trim());
        by_key
            .entry(key)
            .and_modify(|(_, existing)| {
                existing.online_now = true;
                if !player.name.trim().is_empty() {
                    existing.account_name = player.name.trim().to_string();
                }
                if !player.profile.trim().is_empty() {
                    existing.survivor_name = player.profile.trim().to_string();
                }
                if observed > existing.last_seen_dt {
                    existing.last_seen_dt = observed;
                    existing.last_seen.clone_from(&now_text);
                }
            })
            .or_insert_with(|| {
                (
                    display_id,
                    MapSighting {
                        endpoint: snap.endpoint.clone(),
                        server_name: snap.server_name.clone(),
                        map: snap.map.clone(),
                        cluster: snap.cluster.clone(),
                        account_name: player.name.trim().to_string(),
                        survivor_name: player.profile.trim().to_string(),
                        sessions: 0,
                        first_seen: now_text.clone(),
                        first_seen_dt: observed,
                        last_seen: now_text.clone(),
                        last_seen_dt: observed,
                        online_now: true,
                        reading: snap.reading.clone(),
                    },
                )
            });
    }

    by_key
        .into_iter()
        .map(|(key, (display_id, sighting))| (key, display_id, sighting))
        .collect()
}

fn key_for_endpoint(endpoint: &str, raw_id: &str, account: &str, survivor: &str) -> (PlayerKey, String) {
    if valid_id(raw_id) {
        let normalized = raw_id.to_lowercase();
        (PlayerKey::Verified(normalized.clone()), normalized)
    } else {
        let label = if !raw_id.is_empty() {
            raw_id.to_string()
        } else if !account.is_empty() {
            account.to_string()
        } else {
            survivor.to_string()
        };
        (
            PlayerKey::Unresolved {
                endpoint: endpoint.to_string(),
                raw_id: raw_id.to_lowercase(),
                name: format!("{}:{}", account.to_lowercase(), survivor.to_lowercase()),
            },
            label,
        )
    }
}

/// Filter on cluster membership.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum ClusterFilter {
    #[default]
    All,
    Unclustered,
    Cluster(String),
}

impl ClusterFilter {
    fn label(&self) -> String {
        match self {
            Self::All => "All clusters".into(),
            Self::Unclustered => "No cluster".into(),
            Self::Cluster(id) => id.clone(),
        }
    }
}

/// Filter on online status.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum StatusFilter {
    #[default]
    All,
    Online,
    OfflineConfirmed,
    UnknownOffline,
}

impl StatusFilter {
    fn label(self) -> &'static str {
        match self {
            Self::All => "Any status",
            Self::Online => "Online",
            Self::OfflineConfirmed => "Offline",
            Self::UnknownOffline => "May be online",
        }
    }
}

/// Filter on recency of last sighting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum LastSeenFilter {
    #[default]
    Any,
    Last24Hours,
    Last7Days,
    Last30Days,
}

impl LastSeenFilter {
    fn label(self) -> &'static str {
        match self {
            Self::Any => "Any time",
            Self::Last24Hours => "Last 24 hours",
            Self::Last7Days => "Last 7 days",
            Self::Last30Days => "Last 30 days",
        }
    }

    fn cutoff(self, now: NaiveDateTime) -> Option<NaiveDateTime> {
        match self {
            Self::Any => None,
            Self::Last24Hours => Some(now - ChronoDuration::hours(24)),
            Self::Last7Days => Some(now - ChronoDuration::days(7)),
            Self::Last30Days => Some(now - ChronoDuration::days(30)),
        }
    }
}

/// Complete query parameters for O6 search.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct SearchCriteria {
    pub(super) term: String,
    pub(super) cluster: ClusterFilter,
    pub(super) map: Option<String>,
    pub(super) status: StatusFilter,
    pub(super) last_seen: LastSeenFilter,
}

/// Match quality tier. Lower numeric rank appears first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum MatchRank {
    ExactId = 0,
    ExactName = 1,
    Prefix = 2,
    Partial = 3,
    Browse = 4,
}

/// Ranked hit referencing a record in `GlobalPlayerIndex::records`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SearchHit {
    pub(super) record_index: usize,
    pub(super) rank: MatchRank,
}

/// Evaluates `criteria` against `index` and returns ranked hits in O(N) time without re-sorting,
/// preserving `index.records`'s canonical `(online DESC, latest_seen DESC, primary_name ASC, id ASC)` tie-break order.
pub(super) fn query_index(index: &GlobalPlayerIndex, criteria: &SearchCriteria, now: NaiveDateTime) -> Vec<SearchHit> {
    let term = criteria.term.trim().to_lowercase();
    let cutoff = criteria.last_seen.cutoff(now);

    if term.is_empty() {
        let mut hits = Vec::with_capacity(index.records.len());
        for (idx, record) in index.records.iter().enumerate() {
            if matches_filters(record, criteria, cutoff) {
                hits.push(SearchHit {
                    record_index: idx,
                    rank: MatchRank::Browse,
                });
            }
        }
        return hits;
    }

    let mut exact_id = Vec::new();
    let mut exact_name = Vec::new();
    let mut prefix = Vec::new();
    let mut partial = Vec::new();

    for (idx, record) in index.records.iter().enumerate() {
        if !matches_filters(record, criteria, cutoff) {
            continue;
        }
        let Some(rank) = match_rank(record, &term) else {
            continue;
        };
        let hit = SearchHit { record_index: idx, rank };
        match rank {
            MatchRank::ExactId => exact_id.push(hit),
            MatchRank::ExactName => exact_name.push(hit),
            MatchRank::Prefix => prefix.push(hit),
            MatchRank::Partial => partial.push(hit),
            MatchRank::Browse => {}
        }
    }

    let total = exact_id.len() + exact_name.len() + prefix.len() + partial.len();
    let mut hits = Vec::with_capacity(total);
    hits.extend(exact_id);
    hits.extend(exact_name);
    hits.extend(prefix);
    hits.extend(partial);
    hits
}

fn matches_filters(record: &GlobalPlayer, criteria: &SearchCriteria, cutoff: Option<NaiveDateTime>) -> bool {
    let status_ok = match criteria.status {
        StatusFilter::All => true,
        StatusFilter::Online => record.is_online(),
        StatusFilter::OfflineConfirmed => matches!(record.status, GlobalOnlineStatus::OfflineConfirmed),
        StatusFilter::UnknownOffline => matches!(
            record.status,
            GlobalOnlineStatus::OfflineUnconfirmed { .. } | GlobalOnlineStatus::Online { stale_only: true }
        ),
    };
    if !status_ok {
        return false;
    }
    let has_sighting_filter = !matches!(criteria.cluster, ClusterFilter::All) || criteria.map.is_some() || cutoff.is_some();
    if !has_sighting_filter {
        return true;
    }
    record.sightings.iter().any(|s| {
        let cluster_ok = match &criteria.cluster {
            ClusterFilter::All => true,
            ClusterFilter::Unclustered => s.cluster == ClusterMembership::Unclustered,
            ClusterFilter::Cluster(id) => matches!(&s.cluster, ClusterMembership::Cluster(cluster) if cluster == id),
        };
        let map_ok = criteria.map.as_ref().is_none_or(|map| s.map == *map);
        let seen_ok = cutoff.is_none_or(|cut| s.last_seen_dt.is_some_and(|dt| dt >= cut));
        let online_ok = criteria.status != StatusFilter::Online || (s.online_now && !s.reading.is_incomplete());
        cluster_ok && map_ok && seen_ok && online_ok
    })
}

fn match_rank(record: &GlobalPlayer, term: &str) -> Option<MatchRank> {
    if term.is_empty() {
        return Some(MatchRank::Browse);
    }
    if record.id_lower == term {
        return Some(MatchRank::ExactId);
    }
    if record.account_lower.iter().any(|n| n == term) || record.survivor_lower.iter().any(|n| n == term) {
        return Some(MatchRank::ExactName);
    }
    if record.id_lower.starts_with(term)
        || record.account_lower.iter().any(|n| n.starts_with(term))
        || record.survivor_lower.iter().any(|n| n.starts_with(term))
    {
        return Some(MatchRank::Prefix);
    }
    if record.id_lower.contains(term)
        || record.account_lower.iter().any(|n| n.contains(term))
        || record.survivor_lower.iter().any(|n| n.contains(term))
    {
        return Some(MatchRank::Partial);
    }
    None
}

/// Rendering context for local desktop vs connected host O6 global player search.
pub(super) struct GlobalSearchContext<'a> {
    pub(super) remote_host: Option<&'a str>,
    pub(super) history_incomplete: &'a [(String, String)],
    pub(super) loading_count: usize,
    pub(super) can_investigate: bool,
    pub(super) investigate_why: Option<&'a str>,
    pub(super) can_find_in_backups: bool,
    pub(super) backups_why: Option<&'a str>,
    pub(super) show_refresh: bool,
    /// The host can't be asked right now, so what was last found is drawn as it is.
    pub(super) offline: bool,
}

impl Default for GlobalSearchContext<'_> {
    fn default() -> Self {
        Self {
            remote_host: None,
            history_incomplete: &[],
            loading_count: 0,
            can_investigate: true,
            investigate_why: None,
            can_find_in_backups: true,
            backups_why: None,
            show_refresh: false,
            offline: false,
        }
    }
}

/// Actions emitted by the O6 UI for the parent `Players` page to perform after rechecking endpoints.
pub(super) enum GlobalSearchAction {
    Refresh,
    OpenMapPlayers {
        endpoint: String,
        online_tab: bool,
    },
    FindInBackups {
        endpoint: String,
        id: String,
    },
    /// Look for the typed words in the backups of the server whose page is open.
    SearchBackups {
        term: String,
    },
    InvestigateSurvivor {
        eos_id: String,
        names: Vec<String>,
        source_endpoint: Option<String>,
        destination_endpoint: Option<String>,
    },
}

/// What Find a player holds. Never saved.
#[derive(Default)]
pub(super) struct GlobalSearchState {
    pub(super) index: GlobalPlayerIndex,
    /// What is currently in the search text box.
    pub(super) draft_term: String,
    /// When typing last changed `draft_term`, used to debounce query updates.
    debounce_since: Option<Instant>,
    /// Committed search criteria.
    pub(super) criteria: SearchCriteria,
    /// Monotonic query generation; drops obsolete cached results on change.
    query_generation: u64,
    cached_for: Option<(u64, u64)>,
    pub(super) hits: Vec<SearchHit>,
    pub(super) page: usize,
    pub(super) selected: Option<PlayerKey>,
    /// Puts the cursor in the search box the next time it is drawn.
    pub(super) focus: bool,
    /// The ID of the player whose check was just left. Their button takes the focus, or else the search box.
    pub(super) came_from: Option<String>,
}

/// Exact totals and page window for the current O6 query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SearchSummary {
    pub(super) total_indexed: usize,
    pub(super) filtered_total: usize,
    pub(super) total_servers: usize,
    pub(super) page: usize,
    pub(super) total_pages: usize,
    pub(super) range_start: usize,
    pub(super) range_end: usize,
}

impl GlobalSearchState {
    /// Clears cached names, results and search terms (for example when switching to a remote client).
    pub(super) fn clear_for_access_change(&mut self) {
        self.index.clear();
        self.draft_term.clear();
        self.debounce_since = None;
        self.criteria = SearchCriteria::default();
        self.query_generation = self.query_generation.wrapping_add(1);
        self.cached_for = None;
        self.hits.clear();
        self.page = 0;
        self.selected = None;
        self.came_from = None;
    }

    /// Synchronizes the index, clears filters that point to removed/revoked profiles, and refreshes cached hits.
    pub(super) fn sync_and_query(&mut self, snapshots: &[ProfileSnapshot], now: NaiveDateTime) {
        let changed = self.index.sync(snapshots);
        if changed {
            match &self.criteria.cluster {
                ClusterFilter::Cluster(id) if !self.index.coverage.clusters.contains(id) => {
                    self.criteria.cluster = ClusterFilter::All;
                    self.bump_query();
                }
                ClusterFilter::Unclustered if !self.index.coverage.has_unclustered => {
                    self.criteria.cluster = ClusterFilter::All;
                    self.bump_query();
                }
                _ => {}
            }
            if let Some(map) = &self.criteria.map {
                if !self.index.coverage.maps.contains(map) {
                    self.criteria.map = None;
                    self.bump_query();
                }
            }
            self.cached_for = None;
        }
        self.ensure_hits(now);
    }

    /// Returns exact indexed total, filtered match total, and current page bounds.
    pub(super) fn summary(&self) -> SearchSummary {
        let filtered_total = self.hits.len();
        let pages = total_pages(filtered_total);
        let page = self.page.min(pages.saturating_sub(1));
        let start = page * PAGE_SIZE;
        let end = (start + PAGE_SIZE).min(filtered_total);
        SearchSummary {
            total_indexed: self.index.records.len(),
            filtered_total,
            total_servers: self.index.coverage.total_servers,
            page,
            total_pages: pages,
            range_start: if filtered_total == 0 { 0 } else { start + 1 },
            range_end: end,
        }
    }

    /// Immediately sets and commits a search term (for example when jumping from single-server History).
    pub(super) fn set_term(&mut self, term: String) {
        self.draft_term = term.clone();
        self.debounce_since = None;
        if self.criteria.term != term {
            self.criteria.term = term;
            self.bump_query();
        }
    }

    /// Their button is gone, so whoever came back goes on in the search box.
    fn focus_box_for(&mut self, ui: &Ui, left: Option<String>) {
        if left.is_some() {
            self.focus = true;
            ui.ctx().request_repaint();
        }
    }

    fn commit_now(&mut self) {
        self.debounce_since = None;
        if self.criteria.term != self.draft_term {
            self.criteria.term.clone_from(&self.draft_term);
            self.bump_query();
        }
    }

    fn bump_query(&mut self) {
        self.query_generation = self.query_generation.wrapping_add(1);
        self.cached_for = None;
        self.page = 0;
    }

    fn settle_debounce(&mut self, ctx: &egui::Context) {
        let Some(since) = self.debounce_since else {
            return;
        };
        let elapsed = since.elapsed();
        if elapsed >= DEBOUNCE {
            self.commit_now();
        } else {
            ctx.request_repaint_after(DEBOUNCE - elapsed);
        }
    }

    fn ensure_hits(&mut self, now: NaiveDateTime) {
        let key = (self.index.revision, self.query_generation);
        if self.cached_for == Some(key) {
            return;
        }
        self.hits = query_index(&self.index, &self.criteria, now);
        self.cached_for = Some(key);
        let pages = total_pages(self.hits.len());
        if self.page >= pages {
            self.page = pages.saturating_sub(1);
        }
        if let Some(selected) = &self.selected {
            let still_present = self.hits.iter().any(|hit| &self.index.records[hit.record_index].key == selected);
            if !still_present {
                self.selected = None;
            }
        }
    }

    /// Draws Find a player for this PC.
    pub(super) fn show(&mut self, ui: &mut Ui, snapshots: &[ProfileSnapshot], now: DateTime<Local>) -> Option<GlobalSearchAction> {
        self.show_with_context(ui, snapshots, now, &GlobalSearchContext::default())
    }

    /// Draws Find a player for this PC or a connected host and returns any requested action.
    pub(super) fn show_with_context(
        &mut self,
        ui: &mut Ui,
        snapshots: &[ProfileSnapshot],
        now: DateTime<Local>,
        ctx: &GlobalSearchContext<'_>,
    ) -> Option<GlobalSearchAction> {
        if !ctx.offline {
            self.settle_debounce(ui.ctx());
            self.sync_and_query(snapshots, now.naive_local());
        }

        if snapshots.is_empty() && !ctx.offline {
            card(ui, |ui| {
                if let Some(host) = ctx.remote_host {
                    card_title(ui, &format!("No servers on {host}"));
                    ui.label(RichText::new("No servers are currently listed on this host.").color(MUTED));
                } else {
                    card_title(ui, "No servers configured");
                    ui.label(RichText::new("Add a server to search players across your local profiles.").color(MUTED));
                }
            });
            return None;
        }

        let mut action = None;

        // Until the first answers are in, a server that has not answered yet is not one that didn't answer.
        let first_read = ctx.loading_count > 0 && self.index.records.is_empty();

        // Partial history coverage notice when connected host histories are incomplete or failed.
        if !first_read && !ctx.history_incomplete.is_empty() {
            let names: Vec<String> = ctx
                .history_incomplete
                .iter()
                .take(3)
                .map(|(name, why)| format!("{name} ({why})"))
                .collect();
            let more = ctx.history_incomplete.len().saturating_sub(names.len());
            let suffix = if more > 0 { format!(" and {more} more") } else { String::new() };
            banner(
                ui,
                WARN,
                &format!(
                    "The player history of some servers couldn't be read: {}{suffix}. Players seen only there are missing here.",
                    names.join(", ")
                ),
                None,
            );
        }

        if !first_read && !self.index.coverage.incomplete_servers.is_empty() {
            let servers = &self.index.coverage.incomplete_servers;
            let names: Vec<&str> = servers.iter().take(3).map(|(name, _)| name.as_str()).collect();
            let more = servers.len().saturating_sub(names.len());
            let suffix = if more > 0 { format!(" and {more} more") } else { String::new() };
            banner(
                ui,
                WARN,
                &format!(
                    "Some servers didn't answer: {}{suffix}. Players there may be online.",
                    names.join(", ")
                ),
                None,
            );
        }

        if !first_read && !self.index.coverage.unknown_cluster_servers.is_empty() {
            let names: Vec<&str> = self
                .index
                .coverage
                .unknown_cluster_servers
                .iter()
                .take(3)
                .map(String::as_str)
                .collect();
            let more = self.index.coverage.unknown_cluster_servers.len().saturating_sub(names.len());
            let suffix = if more > 0 { format!(" and {more} more") } else { String::new() };
            banner(
                ui,
                WARN,
                &format!(
                    "The cluster of {}{suffix} isn't known. A cluster filter can leave out players seen there.",
                    names.join(", ")
                ),
                None,
            );
        }

        card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                let input = ui.add(
                    search_field(&mut self.draft_term)
                        .hint_text("Name or player ID")
                        .desired_width(285.0),
                );
                if std::mem::take(&mut self.focus) {
                    input.request_focus();
                }
                if input.changed() {
                    self.debounce_since = Some(Instant::now());
                    ui.ctx().request_repaint_after(DEBOUNCE);
                }
                if input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    self.commit_now();
                }
                if !self.draft_term.is_empty() && ui.button("Clear search").clicked() {
                    self.draft_term.clear();
                    self.commit_now();
                }
                if ctx.show_refresh && ui.button("Refresh").clicked() {
                    action = Some(GlobalSearchAction::Refresh);
                }

                // A filter with one choice says nothing.
                let coverage = &self.index.coverage;
                let groups = coverage.clusters.len()
                    + usize::from(coverage.has_unclustered)
                    + usize::from(!coverage.unknown_cluster_servers.is_empty());
                if groups > 1 || self.criteria.cluster != ClusterFilter::All {
                    let mut cluster_changed = false;
                    egui::ComboBox::from_id_salt("global-players-cluster")
                        .truncate()
                        .selected_text(self.criteria.cluster.label())
                        .show_ui(ui, |ui| {
                            cluster_changed |= ui
                                .selectable_value(&mut self.criteria.cluster, ClusterFilter::All, "All clusters")
                                .changed();
                            if self.index.coverage.has_unclustered {
                                cluster_changed |= ui
                                    .selectable_value(&mut self.criteria.cluster, ClusterFilter::Unclustered, "No cluster")
                                    .changed();
                            }
                            for cluster in &self.index.coverage.clusters {
                                cluster_changed |= ui
                                    .selectable_value(&mut self.criteria.cluster, ClusterFilter::Cluster(cluster.clone()), cluster)
                                    .changed();
                            }
                        });
                    if cluster_changed {
                        self.bump_query();
                    }
                }

                if self.index.coverage.maps.len() > 1 || self.criteria.map.is_some() {
                    let mut map_changed = false;
                    let map_label = self.criteria.map.as_deref().map_or_else(|| "All maps".to_string(), map_name);
                    egui::ComboBox::from_id_salt("global-players-map")
                        .truncate()
                        .selected_text(map_label)
                        .show_ui(ui, |ui| {
                            map_changed |= ui.selectable_value(&mut self.criteria.map, None, "All maps").changed();
                            for map in &self.index.coverage.maps {
                                map_changed |= ui
                                    .selectable_value(&mut self.criteria.map, Some(map.clone()), map_name(map))
                                    .changed();
                            }
                        });
                    if map_changed {
                        self.bump_query();
                    }
                }

                // Status filter
                let mut status_changed = false;
                egui::ComboBox::from_id_salt("global-players-status")
                    .selected_text(self.criteria.status.label())
                    .show_ui(ui, |ui| {
                        for choice in [
                            StatusFilter::All,
                            StatusFilter::Online,
                            StatusFilter::OfflineConfirmed,
                            StatusFilter::UnknownOffline,
                        ] {
                            status_changed |= ui.selectable_value(&mut self.criteria.status, choice, choice.label()).changed();
                        }
                    });
                if status_changed {
                    self.bump_query();
                }

                // Last seen filter
                let mut seen_changed = false;
                egui::ComboBox::from_id_salt("global-players-last-seen")
                    .selected_text(self.criteria.last_seen.label())
                    .show_ui(ui, |ui| {
                        for choice in [
                            LastSeenFilter::Any,
                            LastSeenFilter::Last24Hours,
                            LastSeenFilter::Last7Days,
                            LastSeenFilter::Last30Days,
                        ] {
                            seen_changed |= ui.selectable_value(&mut self.criteria.last_seen, choice, choice.label()).changed();
                        }
                    });
                if seen_changed {
                    self.bump_query();
                }
            });

            // Re-evaluate immediately if any filter changed during this frame.
            if !ctx.offline {
                self.ensure_hits(now.naive_local());
            }
        });
        // What is left of it after the lists says that their button is not there.
        let mut back_to = self.came_from.take();
        let summary = self.summary();
        ui.horizontal_wrapped(|ui| {
            let total = summary.total_indexed;
            let shown = summary.filtered_total;
            let count_text = if shown == total {
                format!("{} across {}", plural(total, "player"), plural(summary.total_servers, "server"))
            } else {
                format!(
                    "{shown} of {} across {}",
                    plural(total, "player"),
                    plural(summary.total_servers, "server")
                )
            };
            card_title(ui, &count_text);
            ui.label(
                RichText::new(format!(
                    "{} running, {} stopped",
                    self.index.coverage.live_servers, self.index.coverage.stopped_servers
                ))
                .size(scale::SMALL)
                .color(MUTED),
            );
            if let Some(at) = self.index.coverage.observed_at {
                ui.label(
                    RichText::new(format!("As of {}", when_text(Some(at))))
                        .size(scale::SMALL)
                        .color(MUTED),
                );
            }
            if self.debounce_since.is_some() {
                ui.label(RichText::new("Updating results...").size(scale::SMALL).color(MUTED));
            }
        });
        // On its own line, as the spinner and its words don't wrap. The first read is told in the card below.
        if ctx.loading_count > 0 && !first_read {
            let host = ctx.remote_host.unwrap_or("the host");
            busy_line(
                ui,
                RichText::new(format!("Reading player data from {host}..."))
                    .size(scale::SMALL)
                    .color(MUTED),
            );
        }

        if self.index.records.is_empty() || self.hits.is_empty() {
            card(ui, |ui| match ctx.remote_host {
                Some(host) if first_read => {
                    busy_line(ui, RichText::new(format!("Reading player data from {host}...")).color(MUTED));
                }
                _ => {
                    if let Some(chosen) = self.nobody_found(ui, ctx, &mut back_to) {
                        action = Some(chosen);
                    }
                }
            });
            self.focus_box_for(ui, back_to);
            return action;
        }

        // Paging controls.
        let pages = summary.total_pages;
        let start = summary.page * PAGE_SIZE;
        let end = summary.range_end;
        if pages > 1 {
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(self.page > 0, egui::Button::new("Previous page")).clicked() {
                    self.page = self.page.saturating_sub(1);
                }
                ui.label(
                    RichText::new(format!(
                        "Showing {} to {} of {} (page {} of {pages})",
                        summary.range_start,
                        summary.range_end,
                        summary.filtered_total,
                        summary.page + 1
                    ))
                    .color(MUTED),
                );
                if ui.add_enabled(self.page + 1 < pages, egui::Button::new("Next page")).clicked() {
                    self.page += 1;
                }
            });
        }

        // Keep the selected record reachable even with dozens of sightings.
        let page_hits: Vec<SearchHit> = self.hits[start..end].to_vec();
        egui::ScrollArea::vertical()
            .id_salt(("global-players-results", self.selected.clone(), self.page))
            .auto_shrink(false)
            .show(ui, |ui| {
                if let Some(selected_key) = self.selected.clone() {
                    if let Some(record) = self.index.get_by_key(&selected_key) {
                        if let Some(chosen) = show_player_details(ui, record, &mut self.selected, ctx, &mut back_to) {
                            action = Some(chosen);
                        }
                    }
                }

                // Paginated results list.
                for hit in page_hits {
                    let record = &self.index.records[hit.record_index];
                    let is_selected = self.selected.as_ref() == Some(&record.key);
                    ui.push_id(("global-player-row", &record.key), |ui| {
                        card(ui, |ui| {
                            let identity = |ui: &mut Ui| {
                                ui.horizontal_wrapped(|ui| {
                                    let name = RichText::new(format_record_heading(record));
                                    ui.label(both_ways(ui, name.strong().color(TEXT).size(scale::LEAD)));
                                    status_pill(ui, &record.status);
                                    if record.verified_id().is_none() {
                                        id_not_known(ui);
                                    }
                                });
                                ui.label(RichText::new(&record.display_id).monospace().size(scale::SMALL).color(MUTED));
                            };
                            let activity = |ui: &mut Ui| {
                                ui.label(plural(record.sightings.len(), "server"));
                                ui.colored_label(MUTED, format!("Last seen {}", record.latest_seen_text));
                            };
                            let mut actions = |ui: &mut Ui| {
                                ui.horizontal_wrapped(|ui| {
                                    let (text, says) = if is_selected {
                                        ("Hide details", "Hide details of")
                                    } else {
                                        ("Details", "Details of")
                                    };
                                    let button = ui.add(styled(text, Look::Plain));
                                    if spoken(button, &format!("{says} {}", format_record_heading(record))).clicked() {
                                        self.selected = if is_selected { None } else { Some(record.key.clone()) };
                                    }
                                    if let Some(chosen) =
                                        record.verified_id().and_then(|id| check_button(ui, record, id, ctx, &mut back_to))
                                    {
                                        action = Some(chosen);
                                    }
                                });
                            };
                            let width = ui.available_width();
                            if width >= 900.0 {
                                ui.horizontal(|ui| {
                                    let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(40.0), egui::Sense::hover());
                                    crate::ui::theme::paint_badge(ui.painter(), rect, &record.primary_name, true);
                                    ui.vertical(|ui| {
                                        ui.set_width(width - 605.0);
                                        identity(ui);
                                    });
                                    ui.vertical(|ui| {
                                        ui.set_width(230.0);
                                        activity(ui);
                                    });
                                    ui.vertical(&mut actions);
                                });
                            } else {
                                identity(ui);
                                ui.horizontal_wrapped(activity);
                                actions(ui);
                            }
                        });
                    });
                    ui.add_space(4.0);
                }
            });

        self.focus_box_for(ui, back_to);
        action
    }

    /// Nobody to show, and what can still be tried: the check of a pasted ID, and the backups, which also hold
    /// tribes and players no server here has seen.
    fn nobody_found(&self, ui: &mut Ui, ctx: &GlobalSearchContext<'_>, back_to: &mut Option<String>) -> Option<GlobalSearchAction> {
        let term = self.criteria.term.trim();
        let (title, help) = if self.index.records.is_empty() {
            (
                "No players seen yet",
                "The Hub lists players once they join a server while it runs. For someone who played before that, type a name or ID above and search this server's backups.",
            )
        } else if term.is_empty() {
            ("No matching players", "Try wider filters.")
        } else {
            (
                "No matching players",
                "No server here has seen that name or ID. Try fewer letters or wider filters.",
            )
        };
        card_title(ui, title);
        ui.label(RichText::new(help).color(MUTED));
        let mut action = None;
        ui.horizontal_wrapped(|ui| {
            if valid_id(term) {
                let check = ui.add_enabled(ctx.can_investigate, styled("Check and restore", Look::Plain));
                take_focus(&check, &term.to_lowercase(), back_to);
                if check.on_disabled_hover_text(ctx.investigate_why.unwrap_or_default()).clicked() {
                    let id = term.to_lowercase();
                    // A filter can hide someone whose names and maps are known.
                    let known = self.index.records.iter().find(|r| r.verified_id() == Some(id.as_str()));
                    action = Some(known.map_or_else(
                        || GlobalSearchAction::InvestigateSurvivor {
                            eos_id: id.clone(),
                            names: Vec::new(),
                            source_endpoint: None,
                            destination_endpoint: None,
                        },
                        |record| investigate_action(record, &id),
                    ));
                }
            }
            let search = ui.add_enabled(ctx.can_find_in_backups, styled("Search this server's backups", Look::Plain));
            if search.on_disabled_hover_text(ctx.backups_why.unwrap_or_default()).clicked() {
                action = Some(GlobalSearchAction::SearchBackups { term: term.to_owned() });
            }
        });
        action
    }
}

/// The way on to one player's check, the same in the list and in the details.
fn check_button(
    ui: &mut Ui,
    record: &GlobalPlayer,
    eos_id: &str,
    ctx: &GlobalSearchContext<'_>,
    back_to: &mut Option<String>,
) -> Option<GlobalSearchAction> {
    let button = ui.add_enabled(ctx.can_investigate, styled("Check and restore", Look::Plain));
    take_focus(&button, eos_id, back_to);
    spoken(button, &format!("Check and restore {}", format_record_heading(record)))
        .on_disabled_hover_text(ctx.investigate_why.unwrap_or_default())
        .clicked()
        .then(|| investigate_action(record, eos_id))
}

/// Gives the focus back to the button that opened the check of `back_to`.
fn take_focus(button: &egui::Response, eos_id: &str, back_to: &mut Option<String>) {
    if button.enabled() && back_to.as_deref().is_some_and(|id| id.eq_ignore_ascii_case(eos_id)) {
        *back_to = None;
        button.request_focus();
        button.scroll_to_me(None);
    }
}

fn id_not_known(ui: &mut Ui) {
    ui.scope(|ui| pill(ui, "ID not known", WARN))
        .response
        .on_hover_text("This name was seen without its account ID, so its files can't be matched.");
}

fn total_pages(len: usize) -> usize {
    len.div_ceil(PAGE_SIZE).max(1)
}

fn format_record_heading(record: &GlobalPlayer) -> String {
    let mut parts = Vec::new();
    if !record.account_names.is_empty() {
        parts.push(record.account_names.join(", "));
    }
    let distinct: Vec<_> = record
        .survivor_names
        .iter()
        .filter(|s| !record.account_names.iter().any(|name| name.eq_ignore_ascii_case(s)))
        .map(String::as_str)
        .collect();
    if !distinct.is_empty() {
        let survivors = distinct.join(", ");
        if parts.is_empty() {
            parts.push(survivors);
        } else {
            parts.push(format!("({survivors})"));
        }
    }
    if parts.is_empty() {
        record.display_id.clone()
    } else {
        parts.join(" ")
    }
}

fn status_pill(ui: &mut Ui, status: &GlobalOnlineStatus) {
    match status {
        GlobalOnlineStatus::Online { stale_only: false } => pill(ui, "Online", GOOD),
        GlobalOnlineStatus::Online { stale_only: true } => pill(ui, "May be online", WARN),
        GlobalOnlineStatus::OfflineConfirmed => pill(ui, "Offline", MUTED),
        GlobalOnlineStatus::OfflineUnconfirmed { .. } => pill(ui, "May be online", WARN),
    }
}

fn investigate_action(record: &GlobalPlayer, eos_id: &str) -> GlobalSearchAction {
    let mut names = record.account_names.clone();
    for s in &record.survivor_names {
        if !names.iter().any(|n| n.eq_ignore_ascii_case(s)) {
            names.push(s.clone());
        }
    }
    let source_endpoint = record.sightings.first().map(|s| s.endpoint.clone());
    let destination_endpoint = record.sightings.get(1).map(|s| s.endpoint.clone());
    GlobalSearchAction::InvestigateSurvivor {
        eos_id: eos_id.to_string(),
        names,
        source_endpoint,
        destination_endpoint,
    }
}

fn show_player_details(
    ui: &mut Ui,
    record: &GlobalPlayer,
    selected: &mut Option<PlayerKey>,
    ctx: &GlobalSearchContext<'_>,
    back_to: &mut Option<String>,
) -> Option<GlobalSearchAction> {
    let mut action = None;
    card(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            card_title(ui, &record.primary_name);
            status_pill(ui, &record.status);
            if record.verified_id().is_some() {
                pill(ui, "ID known", LINK);
            } else {
                id_not_known(ui);
            }
            action = record.verified_id().and_then(|id| check_button(ui, record, id, ctx, back_to));
            if ui.button("Copy ID").clicked() {
                ui.ctx().copy_text(record.display_id.clone());
            }
            if ui.button("Close details").clicked() {
                *selected = None;
            }
        });

        ui.label(RichText::new(format!("Account ID: {}", record.display_id)).monospace().color(MUTED));
        if !record.account_names.is_empty() {
            let names = RichText::new(format!("Account names: {}", record.account_names.join(", ")));
            ui.label(both_ways(ui, names.size(scale::SMALL).color(TEXT)));
        }
        if !record.survivor_names.is_empty() {
            let names = RichText::new(format!("Known survivor names: {}", record.survivor_names.join(", ")));
            ui.label(both_ways(ui, names.size(scale::SMALL).color(TEXT)));
        }
        ui.label(
            RichText::new("Sessions are counted for each map and don't show how long someone played.")
                .size(scale::SMALL)
                .color(MUTED),
        );
        if let GlobalOnlineStatus::OfflineUnconfirmed { incomplete_sources } = record.status {
            ui.label(
                RichText::new(format!(
                    "They may be online, as {} didn't answer.",
                    plural(incomplete_sources, "server")
                ))
                .size(scale::SMALL)
                .color(WARN),
            );
        }

        ui.add_space(4.0);
        for sighting in &record.sightings {
            ui.push_id(("global-sighting", &sighting.endpoint), |ui| {
                entry_row(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(&sighting.server_name).strong().color(TEXT));
                        ui.label(RichText::new(map_name(&sighting.map)).color(MUTED));
                        match &sighting.cluster {
                            ClusterMembership::Cluster(id) => pill(ui, &format!("Cluster {id}"), LINK),
                            ClusterMembership::Unclustered => {}
                            ClusterMembership::Unknown => pill(ui, "Cluster unknown", WARN),
                        }
                        if sighting.online_now {
                            pill(
                                ui,
                                if sighting.reading.is_incomplete() {
                                    "Online, not confirmed"
                                } else {
                                    "Online now"
                                },
                                if sighting.reading.is_incomplete() { WARN } else { GOOD },
                            );
                        } else if let OnlineReading::Incomplete(why) = &sighting.reading {
                            pill(ui, why, WARN);
                        }
                        if ui.button("Open Players").clicked() {
                            action = Some(GlobalSearchAction::OpenMapPlayers {
                                endpoint: sighting.endpoint.clone(),
                                online_tab: sighting.online_now,
                            });
                        }
                        let backups_btn = ui.add_enabled(ctx.can_find_in_backups, egui::Button::new("Find in backups..."));
                        if backups_btn.on_disabled_hover_text(ctx.backups_why.unwrap_or_default()).clicked() {
                            action = Some(GlobalSearchAction::FindInBackups {
                                endpoint: sighting.endpoint.clone(),
                                id: record.display_id.clone(),
                            });
                        }
                    });
                    let mut details = Vec::new();
                    if !sighting.account_name.is_empty() {
                        details.push(format!("Account: {}", sighting.account_name));
                    }
                    if !sighting.survivor_name.is_empty() {
                        details.push(format!("Survivor: {}", sighting.survivor_name));
                    }
                    details.push(format!("Sessions on map: {}", sighting.sessions));
                    let first = sighting.first_seen_dt.map_or_else(|| sighting.first_seen.clone(), moment_text);
                    let last = sighting.last_seen_dt.map_or_else(|| sighting.last_seen.clone(), moment_text);
                    if !first.trim().is_empty() {
                        details.push(format!("First seen: {first}"));
                    }
                    if !last.trim().is_empty() {
                        details.push(format!("Last seen: {last}"));
                    }
                    let details = RichText::new(details.join(", ")).size(scale::SMALL).color(MUTED);
                    ui.label(both_ways(ui, details));
                });
            });
            ui.add_space(4.0);
        }
    });
    ui.add_space(6.0);
    action
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(
        endpoint: &str,
        name: &str,
        map: &str,
        cluster: &str,
        history: Arc<Vec<HistoryEntry>>,
        online: Vec<Player>,
        reading: OnlineReading,
    ) -> ProfileSnapshot {
        ProfileSnapshot {
            endpoint: endpoint.into(),
            server_name: name.into(),
            map: map.into(),
            cluster: ClusterMembership::from_id(cluster),
            history,
            online_players: online,
            reading,
            observed_at: Local::now(),
        }
    }

    #[test]
    fn groups_only_by_verified_eos_id_and_keeps_same_name_and_unresolved_separate() {
        let id_a = "000e11a3b2c4d5e6f708192a3b4c5d6e";
        let id_b = "111e11a3b2c4d5e6f708192a3b4c5d6e";
        let s1 = snapshot(
            "island",
            "Island Main",
            "TheIsland_WP",
            "alpha",
            Arc::new(vec![
                HistoryEntry {
                    name: "Rex".into(),
                    profile: "Bob".into(),
                    id: id_a.to_uppercase(),
                    first_seen: "2026-11-01 10:00".into(),
                    last_seen: "2026-11-10 12:00".into(),
                    sessions: 4,
                },
                HistoryEntry {
                    name: "Rex".into(),
                    profile: "OtherBob".into(),
                    id: id_b.into(),
                    first_seen: "2026-11-02 10:00".into(),
                    last_seen: "2026-11-09 12:00".into(),
                    sessions: 2,
                },
                HistoryEntry {
                    name: "Ghost".into(),
                    profile: String::new(),
                    id: "player42".into(),
                    first_seen: "2026-11-03 10:00".into(),
                    last_seen: "2026-11-03 11:00".into(),
                    sessions: 1,
                },
            ]),
            Vec::new(),
            OnlineReading::Live,
        );
        let s2 = snapshot(
            "rag",
            "Ragnarok",
            "Ragnarok_WP",
            "alpha",
            Arc::new(vec![
                HistoryEntry {
                    name: "Rex".into(),
                    profile: "BobRag".into(),
                    id: id_a.into(),
                    first_seen: "2026-11-05 10:00".into(),
                    last_seen: "2026-11-12 18:00".into(),
                    sessions: 3,
                },
                HistoryEntry {
                    name: "Ghost".into(),
                    profile: String::new(),
                    id: "player42".into(),
                    first_seen: "2026-11-04 10:00".into(),
                    last_seen: "2026-11-04 11:00".into(),
                    sessions: 1,
                },
            ]),
            Vec::new(),
            OnlineReading::Stopped,
        );

        let mut index = GlobalPlayerIndex::default();
        assert!(index.sync(&[s1, s2]));
        // Verified id_a merged across 2 maps; verified id_b separate; two unresolved player42 stay separate per map.
        assert_eq!(index.records.len(), 4);
        let a = index
            .records
            .iter()
            .find(|r| r.verified_id() == Some(id_a))
            .expect("merged verified player");
        assert_eq!(a.sightings.len(), 2);
        assert_eq!(a.sightings[0].sessions, 3, "session counts stay per map");
        assert_eq!(a.sightings[1].sessions, 4);
        assert_eq!(a.survivor_names.len(), 2);
        let mut repeated = a.clone();
        repeated.account_names = vec!["Coral".into()];
        repeated.survivor_names = vec!["coral".into(), "Skye".into()];
        assert_eq!(format_record_heading(&repeated), "Coral (Skye)");
        repeated.survivor_names.pop();
        assert_eq!(format_record_heading(&repeated), "Coral");
        let unresolved_count = index.records.iter().filter(|r| r.verified_id().is_none()).count();
        assert_eq!(unresolved_count, 2, "unresolved IDs never merge across maps");
    }

    #[test]
    fn ranks_exact_id_then_exact_name_then_prefix_then_partial() {
        let exact_id = "000e11a3b2c4d5e6f708192a3b4c5d6e";
        let prefix_id = "000e11a3b2c4d5e6f708192a3b4c5d6f";
        let s1 = snapshot(
            "island",
            "Island",
            "TheIsland_WP",
            "",
            Arc::new(vec![
                HistoryEntry {
                    name: "SuperRex".into(),
                    id: "222e11a3b2c4d5e6f708192a3b4c5d6e".into(),
                    last_seen: "2026-11-10 12:00".into(),
                    ..Default::default()
                },
                HistoryEntry {
                    name: "Rexington".into(),
                    id: "333e11a3b2c4d5e6f708192a3b4c5d6e".into(),
                    last_seen: "2026-11-10 12:00".into(),
                    ..Default::default()
                },
                HistoryEntry {
                    name: "Rex".into(),
                    id: prefix_id.into(),
                    last_seen: "2026-11-10 12:00".into(),
                    ..Default::default()
                },
                HistoryEntry {
                    name: "Other".into(),
                    id: exact_id.into(),
                    last_seen: "2026-11-10 12:00".into(),
                    ..Default::default()
                },
            ]),
            Vec::new(),
            OnlineReading::Live,
        );
        let mut index = GlobalPlayerIndex::default();
        index.sync(&[s1]);
        let now = NaiveDateTime::parse_from_str("2026-11-15 00:00", "%Y-%m-%d %H:%M").unwrap();

        let by_id = query_index(
            &index,
            &SearchCriteria {
                term: exact_id.into(),
                ..Default::default()
            },
            now,
        );
        assert_eq!(by_id.len(), 1);
        assert_eq!(by_id[0].rank, MatchRank::ExactId);

        let by_name = query_index(
            &index,
            &SearchCriteria {
                term: "rex".into(),
                ..Default::default()
            },
            now,
        );
        let ranks: Vec<(&str, MatchRank)> = by_name
            .iter()
            .map(|h| (index.records[h.record_index].primary_name.as_str(), h.rank))
            .collect();
        assert_eq!(
            ranks,
            vec![
                ("Rex", MatchRank::ExactName),
                ("Rexington", MatchRank::Prefix),
                ("SuperRex", MatchRank::Partial),
            ]
        );
    }

    #[test]
    fn local_search_only_reports_current_complete_rosters_as_live() {
        let servers = [Server::default()];
        let mut entry = Live {
            state: State::Running,
            ..Live::default()
        };
        entry.players.push(Player {
            name: "Amy".into(),
            id: "000e11a3b2c4d5e6f708192a3b4c5d6e".into(),
            profile: String::new(),
        });
        let capture = |live: &Live| ProfileSnapshot::capture_all(&servers, std::slice::from_ref(live), Local::now()).remove(0);
        assert!(OnlineReading::from_live(None).is_incomplete());
        assert!(capture(&entry).reading.is_incomplete());
        entry.roster_at = Some(Instant::now() - Duration::from_secs(90));
        assert!(capture(&entry).online_players.is_empty());
        entry.roster_at = Some(Instant::now());
        entry.roster_partial = true;
        assert!(capture(&entry).reading.is_incomplete());
        // The connected client can still have names cached from an earlier reading.
        let mut partial = capture(&entry);
        partial.online_players.clone_from(&entry.players);
        let mut index = GlobalPlayerIndex::default();
        index.sync(&[partial]);
        let record = &index.records[0];
        assert!(!record.is_online());
        assert!(record.latest_seen.is_none());
        assert!(matches_filters(
            record,
            &SearchCriteria {
                status: StatusFilter::UnknownOffline,
                ..Default::default()
            },
            None
        ));
        entry.roster_partial = false;
        assert_eq!(capture(&entry).online_players, entry.players);
        entry.recovery_run = crate::engine::RunFiles::capture(&servers[0], "Ragnarok_WP?listen");
        assert_eq!(capture(&entry).map, "Ragnarok_WP");
        entry.console_down = true;
        assert!(capture(&entry).online_players.is_empty());
        entry.state = State::Stopped;
        assert_eq!(capture(&entry).map, servers[0].map);
    }

    #[test]
    fn incomplete_console_reading_prevents_proving_offline() {
        let id = "000e11a3b2c4d5e6f708192a3b4c5d6e";
        let s1 = snapshot(
            "island",
            "Island",
            "TheIsland_WP",
            "c1",
            Arc::new(vec![HistoryEntry {
                name: "Amy".into(),
                id: id.into(),
                last_seen: "2026-11-10 12:00".into(),
                ..Default::default()
            }]),
            Vec::new(),
            OnlineReading::Live,
        );
        let s2 = snapshot(
            "rag",
            "Ragnarok",
            "Ragnarok_WP",
            "c1",
            Arc::new(Vec::new()),
            Vec::new(),
            OnlineReading::Incomplete("Console is disconnected".into()),
        );
        let mut index = GlobalPlayerIndex::default();
        index.sync(&[s1, s2]);
        assert_eq!(index.coverage.incomplete_servers.len(), 1);
        assert_eq!(
            index.records[0].status,
            GlobalOnlineStatus::OfflineUnconfirmed { incomplete_sources: 1 }
        );
    }

    #[test]
    fn per_endpoint_generation_rebuilds_only_changed_server() {
        let h1 = Arc::new(vec![HistoryEntry {
            name: "Amy".into(),
            id: "000e11a3b2c4d5e6f708192a3b4c5d6e".into(),
            ..Default::default()
        }]);
        let h2 = Arc::new(vec![HistoryEntry {
            name: "Bob".into(),
            id: "111e11a3b2c4d5e6f708192a3b4c5d6e".into(),
            ..Default::default()
        }]);
        let s1 = snapshot("a", "A", "TheIsland_WP", "", h1, Vec::new(), OnlineReading::Stopped);
        let s2 = snapshot("b", "B", "Ragnarok_WP", "", h2, Vec::new(), OnlineReading::Stopped);

        let mut index = GlobalPlayerIndex::default();
        assert!(index.sync(&[s1.clone(), s2.clone()]));
        let gen_a = index.endpoint_generation("a").unwrap();
        let gen_b = index.endpoint_generation("b").unwrap();

        // Identical snapshot causes no rebuild.
        assert!(!index.sync(&[s1.clone(), s2]));
        assert_eq!(index.endpoint_generation("a"), Some(gen_a));
        assert_eq!(index.endpoint_generation("b"), Some(gen_b));

        // Changing only server b rebuilds only b.
        let s2_updated = snapshot(
            "b",
            "B",
            "Ragnarok_WP",
            "",
            Arc::new(vec![HistoryEntry {
                name: "Bob".into(),
                id: "111e11a3b2c4d5e6f708192a3b4c5d6e".into(),
                sessions: 5,
                ..Default::default()
            }]),
            Vec::new(),
            OnlineReading::Stopped,
        );
        assert!(index.sync(&[s1, s2_updated]));
        assert_eq!(index.endpoint_generation("a"), Some(gen_a));
        assert_ne!(index.endpoint_generation("b"), Some(gen_b));
    }

    #[test]
    fn filters_by_cluster_map_status_and_last_seen_window() {
        let now = NaiveDateTime::parse_from_str("2026-11-20 12:00", "%Y-%m-%d %H:%M").unwrap();
        let s1 = snapshot(
            "a",
            "Island",
            "TheIsland_WP",
            "c1",
            Arc::new(vec![
                HistoryEntry {
                    name: "Recent".into(),
                    id: "000e11a3b2c4d5e6f708192a3b4c5d6e".into(),
                    last_seen: "2026-11-20 10:00".into(),
                    ..Default::default()
                },
                HistoryEntry {
                    name: "Old".into(),
                    id: "111e11a3b2c4d5e6f708192a3b4c5d6e".into(),
                    last_seen: "2026-10-01 10:00".into(),
                    ..Default::default()
                },
            ]),
            vec![Player {
                name: "Recent".into(),
                profile: String::new(),
                id: "000e11a3b2c4d5e6f708192a3b4c5d6e".into(),
            }],
            OnlineReading::Live,
        );
        let s2 = snapshot(
            "b",
            "Scorched",
            "ScorchedEarth_WP",
            "",
            Arc::new(vec![HistoryEntry {
                name: "Solo".into(),
                id: "222e11a3b2c4d5e6f708192a3b4c5d6e".into(),
                last_seen: "2026-11-19 10:00".into(),
                ..Default::default()
            }]),
            Vec::new(),
            OnlineReading::Stopped,
        );

        let mut index = GlobalPlayerIndex::default();
        index.sync(&[s1, s2]);

        let only_c1_recent = query_index(
            &index,
            &SearchCriteria {
                cluster: ClusterFilter::Cluster("c1".into()),
                last_seen: LastSeenFilter::Last24Hours,
                status: StatusFilter::Online,
                ..Default::default()
            },
            now,
        );
        assert_eq!(only_c1_recent.len(), 1);
        assert_eq!(index.records[only_c1_recent[0].record_index].primary_name, "Recent");

        let only_scorched = query_index(
            &index,
            &SearchCriteria {
                map: Some("ScorchedEarth_WP".into()),
                cluster: ClusterFilter::Unclustered,
                ..Default::default()
            },
            now,
        );
        assert_eq!(only_scorched.len(), 1);
        assert_eq!(index.records[only_scorched[0].record_index].primary_name, "Solo");
    }

    #[test]
    fn parses_remote_rfc3339_utc_timestamps_for_recency_sorting_and_filters() {
        let now_local = Local::now();
        let recent_utc = (now_local - ChronoDuration::hours(2))
            .with_timezone(&chrono::Utc)
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let old_utc = (now_local - ChronoDuration::days(14))
            .with_timezone(&chrono::Utc)
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let snap = snapshot(
            "remote-a",
            "Remote Island",
            "TheIsland_WP",
            "alpha",
            Arc::new(vec![
                HistoryEntry {
                    name: "OlderPlayer".into(),
                    profile: String::new(),
                    id: "111e11a3b2c4d5e6f708192a3b4c5d6e".into(),
                    first_seen: old_utc.clone(),
                    last_seen: old_utc,
                    sessions: 2,
                },
                HistoryEntry {
                    name: "RecentPlayer".into(),
                    profile: String::new(),
                    id: "000e11a3b2c4d5e6f708192a3b4c5d6e".into(),
                    first_seen: recent_utc.clone(),
                    last_seen: recent_utc,
                    sessions: 5,
                },
            ]),
            Vec::new(),
            OnlineReading::Stopped,
        );
        let mut index = GlobalPlayerIndex::default();
        index.sync(&[snap]);
        let hits_24h = query_index(
            &index,
            &SearchCriteria {
                last_seen: LastSeenFilter::Last24Hours,
                ..Default::default()
            },
            now_local.naive_local(),
        );
        assert_eq!(hits_24h.len(), 1);
        assert_eq!(index.records[hits_24h[0].record_index].primary_name, "RecentPlayer");
    }

    #[test]
    fn cross_sighting_filters_require_matching_sighting_for_cluster_map_and_recency() {
        let now = NaiveDateTime::parse_from_str("2026-11-20 12:00", "%Y-%m-%d %H:%M").unwrap();
        let eos_id = "000e11a3b2c4d5e6f708192a3b4c5d6e";
        let alpha_island = snapshot(
            "alpha-island",
            "Alpha Island",
            "TheIsland_WP",
            "alpha",
            Arc::new(vec![HistoryEntry {
                name: "Traveler".into(),
                profile: "OldSelf".into(),
                id: eos_id.into(),
                first_seen: "2026-09-01 10:00".into(),
                last_seen: "2026-09-02 10:00".into(),
                sessions: 2,
            }]),
            Vec::new(),
            OnlineReading::Stopped,
        );
        let beta_rag = snapshot(
            "beta-rag",
            "Beta Rag",
            "Ragnarok_WP",
            "beta",
            Arc::new(vec![HistoryEntry {
                name: "Traveler".into(),
                profile: "NewSelf".into(),
                id: eos_id.into(),
                first_seen: "2026-11-19 10:00".into(),
                last_seen: "2026-11-20 11:00".into(),
                sessions: 4,
            }]),
            Vec::new(),
            OnlineReading::Stopped,
        );
        let mut index = GlobalPlayerIndex::default();
        index.sync(&[alpha_island, beta_rag]);

        // Must NOT match Cluster=alpha + Map=Ragnarok_WP (those came from two different sightings).
        let mismatch_map = query_index(
            &index,
            &SearchCriteria {
                cluster: ClusterFilter::Cluster("alpha".into()),
                map: Some("Ragnarok_WP".into()),
                ..Default::default()
            },
            now,
        );
        assert!(mismatch_map.is_empty());

        // Must NOT match Cluster=alpha + Last24Hours (alpha sighting was 2 months ago).
        let mismatch_time = query_index(
            &index,
            &SearchCriteria {
                cluster: ClusterFilter::Cluster("alpha".into()),
                last_seen: LastSeenFilter::Last24Hours,
                ..Default::default()
            },
            now,
        );
        assert!(mismatch_time.is_empty());

        // Matches Cluster=beta + Map=Ragnarok_WP + Last24Hours.
        let matching = query_index(
            &index,
            &SearchCriteria {
                cluster: ClusterFilter::Cluster("beta".into()),
                map: Some("Ragnarok_WP".into()),
                last_seen: LastSeenFilter::Last24Hours,
                ..Default::default()
            },
            now,
        );
        assert_eq!(matching.len(), 1);
    }

    #[test]
    fn workload_12000_entries_filters_pages_and_drops_revoked_profiles_with_exact_totals() {
        let now = NaiveDateTime::parse_from_str("2026-11-20 12:00", "%Y-%m-%d %H:%M").unwrap();
        let maps = ["TheIsland_WP", "ScorchedEarth_WP", "Ragnarok_WP", "Aberration_WP"];
        let mut snapshots = Vec::with_capacity(12);

        // 12 servers x 1,000 unique players = 12,000 entries:
        // servers 0..4 -> cluster "alpha", 4..8 -> cluster "beta", 8..12 -> unclustered.
        for server_idx in 0..12usize {
            let cluster = if server_idx < 4 {
                "alpha"
            } else if server_idx < 8 {
                "beta"
            } else {
                ""
            };
            let map = maps[server_idx % maps.len()];
            let mut entries = Vec::with_capacity(1_000);
            for local_idx in 0..1_000usize {
                let global_id = server_idx * 1_000 + local_idx;
                let eos = format!("{global_id:032x}");
                let last_seen = if local_idx < 250 { "2026-11-20 11:00" } else { "2026-10-01 08:00" };
                entries.push(HistoryEntry {
                    name: format!("Survivor{global_id:05}"),
                    profile: format!("Char{local_idx:04}"),
                    id: eos,
                    first_seen: "2026-09-01 08:00".into(),
                    last_seen: last_seen.into(),
                    sessions: (local_idx % 9 + 1) as u32,
                });
            }
            let online = if server_idx == 0 {
                vec![Player {
                    name: "Survivor00000".into(),
                    profile: "Char0000".into(),
                    id: format!("{:032x}", 0usize),
                }]
            } else {
                Vec::new()
            };
            let reading = match server_idx {
                0 => OnlineReading::Live,
                1 => OnlineReading::Incomplete("Console is disconnected".into()),
                _ => OnlineReading::Stopped,
            };
            snapshots.push(snapshot(
                &format!("srv-{server_idx:02}"),
                &format!("Server {server_idx:02}"),
                map,
                cluster,
                Arc::new(entries),
                online,
                reading,
            ));
        }

        let mut state = GlobalSearchState::default();
        let started = std::time::Instant::now();
        state.sync_and_query(&snapshots, now);
        let cold = started.elapsed();
        let started = std::time::Instant::now();
        state.sync_and_query(&snapshots, now);
        let cached = started.elapsed();

        // Full 12,000-entry browse totals and paging.
        let full = state.summary();
        assert_eq!(full.total_indexed, 12_000);
        assert_eq!(full.filtered_total, 12_000);
        assert_eq!(full.total_servers, 12);
        assert_eq!(full.total_pages, 240);
        assert_eq!((full.range_start, full.range_end), (1, PAGE_SIZE));

        // Verify exact filtered totals across cluster, map, recency and status.
        let started = std::time::Instant::now();
        state.criteria.cluster = ClusterFilter::Cluster("alpha".into());
        state.criteria.last_seen = LastSeenFilter::Last24Hours;
        state.bump_query();
        state.ensure_hits(now);
        let alpha_recent = state.summary();
        eprintln!(
            "12,000 players: cold {cold:?}, cached {cached:?}, cluster and recency filter {:?}",
            started.elapsed()
        );
        assert_eq!(alpha_recent.total_indexed, 12_000);
        assert_eq!(alpha_recent.filtered_total, 1_000, "4 alpha servers x 250 recent players");
        assert_eq!(alpha_recent.total_pages, 20);

        // Unclustered + exact prefix search.
        state.criteria.cluster = ClusterFilter::Unclustered;
        state.criteria.last_seen = LastSeenFilter::Any;
        state.set_term("Survivor085".into());
        state.ensure_hits(now);
        let unclustered_prefix = state.summary();
        assert_eq!(unclustered_prefix.filtered_total, 100, "Survivor08500..Survivor08599");
        assert_eq!(unclustered_prefix.total_pages, 2);

        // Exact EOS ID ranks first even among 12,000 records.
        state.criteria = SearchCriteria::default();
        let target_eos = format!("{:032x}", 7_543usize);
        state.set_term(target_eos.clone());
        state.ensure_hits(now);
        assert_eq!(state.hits.len(), 1);
        assert_eq!(state.hits[0].rank, MatchRank::ExactId);
        assert_eq!(
            state.index.records[state.hits[0].record_index].verified_id(),
            Some(target_eos.as_str())
        );

        // Select a player from an unclustered server (srv-11), jump to a deep page, and filter Unclustered.
        state.criteria = SearchCriteria {
            cluster: ClusterFilter::Unclustered,
            ..Default::default()
        };
        state.bump_query();
        state.ensure_hits(now);
        state.page = 75;
        let revoked_key = PlayerKey::Verified(format!("{:032x}", 11_000usize));
        assert!(state.index.get_by_key(&revoked_key).is_some());
        state.selected = Some(revoked_key.clone());

        // Simulate revoking/hiding all 4 unclustered servers (srv-08..11).
        let reduced = &snapshots[..8];
        state.sync_and_query(reduced, now);
        assert_eq!(
            state.criteria.cluster,
            ClusterFilter::All,
            "removed unclustered filter resets automatically"
        );
        assert!(state.selected.is_none(), "selected player from revoked profile is cleared");
        assert!(state.index.get_by_key(&revoked_key).is_none());
        let after_revoke = state.summary();
        assert_eq!(after_revoke.total_indexed, 8_000, "revoked profiles contribute zero to totals");
        assert_eq!(after_revoke.filtered_total, 8_000);
        assert_eq!(after_revoke.total_servers, 8);
        assert_eq!(after_revoke.total_pages, 160);
        assert!(after_revoke.page < after_revoke.total_pages);

        // Updating a single remaining server rebuilds only that endpoint's generation.
        let gen_before: Vec<u64> = (0..8)
            .map(|i| state.index.endpoint_generation(&format!("srv-{i:02}")).unwrap())
            .collect();
        let mut updated = reduced.to_vec();
        updated[3].history = Arc::new(updated[3].history.iter().cloned().collect());
        state.sync_and_query(&updated, now);
        for (i, before) in gen_before.into_iter().enumerate() {
            let gen_now = state.index.endpoint_generation(&format!("srv-{i:02}")).unwrap();
            if i == 3 {
                assert_ne!(gen_now, before, "changed server rebuilt");
            } else {
                assert_eq!(gen_now, before, "unchanged server kept generation");
            }
        }
    }

    #[test]
    fn unknown_cluster_membership_never_matches_cluster_or_unclustered_filters() {
        let now = NaiveDateTime::parse_from_str("2026-11-20 12:00", "%Y-%m-%d %H:%M").unwrap();
        let make = |endpoint: &str, name: &str, eos: &str, cluster: ClusterMembership| ProfileSnapshot {
            endpoint: endpoint.into(),
            server_name: name.into(),
            map: "TheIsland_WP".into(),
            cluster,
            history: Arc::new(vec![HistoryEntry {
                name: name.into(),
                id: eos.into(),
                last_seen: "2026-11-20 11:00".into(),
                ..Default::default()
            }]),
            online_players: Vec::new(),
            reading: OnlineReading::Stopped,
            observed_at: Local::now(),
        };
        let a = make(
            "a",
            "Clustered",
            "000e11a3b2c4d5e6f708192a3b4c5d6e",
            ClusterMembership::Cluster("alpha".into()),
        );
        let b = make("b", "Solo", "111e11a3b2c4d5e6f708192a3b4c5d6e", ClusterMembership::Unclustered);
        let c_unknown = make("c", "Pending", "222e11a3b2c4d5e6f708192a3b4c5d6e", ClusterMembership::Unknown);

        let mut index = GlobalPlayerIndex::default();
        assert!(index.sync(&[a.clone(), b.clone(), c_unknown]));
        assert_eq!(index.coverage.unknown_cluster_servers, vec!["Pending"]);
        assert!(index.coverage.has_unclustered);
        assert_eq!(index.coverage.clusters, vec!["alpha"]);

        let all = query_index(&index, &SearchCriteria::default(), now);
        assert_eq!(all.len(), 3);

        let unclustered = query_index(
            &index,
            &SearchCriteria {
                cluster: ClusterFilter::Unclustered,
                ..Default::default()
            },
            now,
        );
        assert_eq!(unclustered.len(), 1);
        assert_eq!(index.records[unclustered[0].record_index].primary_name, "Solo");

        let alpha = query_index(
            &index,
            &SearchCriteria {
                cluster: ClusterFilter::Cluster("alpha".into()),
                ..Default::default()
            },
            now,
        );
        assert_eq!(alpha.len(), 1);
        assert_eq!(index.records[alpha[0].record_index].primary_name, "Clustered");

        // Once server C's cluster resolves, only C's bucket rebuilds and alpha now includes C.
        let gen_a = index.endpoint_generation("a").unwrap();
        let gen_b = index.endpoint_generation("b").unwrap();
        let gen_c = index.endpoint_generation("c").unwrap();
        let c_resolved = make(
            "c",
            "Pending",
            "222e11a3b2c4d5e6f708192a3b4c5d6e",
            ClusterMembership::Cluster("alpha".into()),
        );
        assert!(index.sync(&[a, b, c_resolved]));
        assert_eq!(index.endpoint_generation("a"), Some(gen_a));
        assert_eq!(index.endpoint_generation("b"), Some(gen_b));
        assert_ne!(index.endpoint_generation("c"), Some(gen_c));
        assert!(index.coverage.unknown_cluster_servers.is_empty());

        let alpha_after = query_index(
            &index,
            &SearchCriteria {
                cluster: ClusterFilter::Cluster("alpha".into()),
                ..Default::default()
            },
            now,
        );
        assert_eq!(alpha_after.len(), 2);
    }

    #[test]
    fn local_search_uses_active_running_map_and_cluster_and_marks_guessed_run_unknown() {
        let mut server = Server {
            name: "Island".into(),
            endpoint: "one".into(),
            map: "TheIsland_WP".into(),
            cluster_id: "next-beta".into(),
            ..Server::default()
        };
        let mut entry = Live {
            state: State::Running,
            recovery_run: crate::engine::RunFiles::capture(&server, "Ragnarok_WP?listen -clusterID=live-alpha"),
            ..Live::default()
        };

        let running = ProfileSnapshot::capture_all(std::slice::from_ref(&server), std::slice::from_ref(&entry), Local::now()).remove(0);
        assert_eq!(running.map, "Ragnarok_WP");
        assert_eq!(running.cluster, ClusterMembership::Cluster("live-alpha".into()));

        // Guessed reattached run must not claim next-start cluster or unclustered.
        entry.recovery_run = None;
        entry.run_binds = Some(crate::launch::Effective {
            guessed: true,
            cluster_id: "guessed".into(),
            ..crate::launch::Effective::default()
        });
        let guessed = ProfileSnapshot::capture_all(std::slice::from_ref(&server), std::slice::from_ref(&entry), Local::now()).remove(0);
        assert_eq!(guessed.cluster, ClusterMembership::Unknown);

        // Stopped server resolves effective cluster including -ClusterID in extra_args.
        entry.state = State::Stopped;
        entry.run_binds = None;
        server.cluster_id.clear();
        server.extra_args = "-ClusterID=from-extra".into();
        let stopped = ProfileSnapshot::capture_all(std::slice::from_ref(&server), std::slice::from_ref(&entry), Local::now()).remove(0);
        assert_eq!(stopped.map, "TheIsland_WP");
        assert_eq!(stopped.cluster, ClusterMembership::Cluster("from-extra".into()));
    }
}
