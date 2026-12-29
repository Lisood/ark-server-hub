//! Bind Find survivor to the host's verified ZIP and the live evidence that
//! the operator saw. A token is a freshness check. Restore permission and a
//! single-use, caller-bound plan are still required.
use super::*;
use crate::{engine::restore::RecoveryAccess, host::canonical_digest};
use std::sync::Arc;

type Checked<T> = std::result::Result<T, &'static str>;
const STALE: &str =
    "Something changed since the check, or it was incomplete. Stop the servers in it, test the backup and check the cluster again.";
const VERIFY: &str = "Test this world backup on the host and check again within five minutes.";

fn evidence(profiles: &[ProfileTarget], live: &[LiveFinding], endpoint: &str, entry: &str) -> Checked<(String, bool)> {
    let mut maps = Vec::new();
    let mut files = Vec::new();
    let mut replaces = false;
    for p in profiles {
        if p.invalid_cluster_id
            || p.run_resolution_error.is_some()
            || p.online_now
            || (!p.cluster_id.is_empty() && p.active_cluster_dir.is_none())
            || backup::investigation::coverage_problem(&p.install, p.active_saves.as_deref(), p.active_cluster_dir.as_deref()).is_some()
        {
            return Err(STALE);
        }
        let root = crate::paths::resolve(&p.install).map_err(|_| STALE)?;
        maps.push(json!([
            p.endpoint,
            p.map,
            p.cluster_id,
            root,
            p.active_saves,
            p.active_cluster_dir,
            p.active_backups,
            p.backup_base
        ]));
    }
    for f in live {
        if f.endpoints.len() != 1 || f.save_in_progress || f.server_running {
            return Err(STALE);
        }
        if f.kind == LiveKind::ActiveArkProfile {
            if replaces || f.endpoints[0] != endpoint || f.file_name != entry {
                return Err(STALE);
            }
            replaces = true;
        }
        let dir = profiles
            .iter()
            .find(|p| p.endpoint == f.endpoints[0])
            .and_then(|p| p.active_saves.as_ref())
            .ok_or(STALE)?;
        let file = File::open(dir.join(&f.file_name)).map_err(|_| STALE)?;
        let meta = file.metadata().map_err(|_| STALE)?;
        if meta.len() != f.size || meta.modified().ok().map(DateTime::<Local>::from) != f.modified {
            return Err(STALE);
        }
        let stamp = backup::ArchiveStamp::read(&file).map_err(|_| STALE)?;
        files.push(canonical_digest(&json!([f.endpoints, f.file_name, format!("{stamp:?}")])));
    }
    files.sort();
    Ok((canonical_digest(&json!([maps, files])), replaces))
}

fn revision(receipt: &str, profile: &ProfileTarget, name: &str, entry: &str, size: u64, crc: u32, evidence: &str) -> String {
    canonical_digest(&json!([receipt, profile.endpoint, profile.map, name, entry, size, crc, evidence]))
}

// Recompute the same scope at scan, preview and commit. Unclustered profiles
// have no boundary to rely on. A shared save or transfer directory across
// cluster IDs is ambiguous, so never silently leave one side out.
fn affected(engine: &Engine, endpoint: &str, eos: &str, restricted: bool) -> Checked<Vec<ProfileTarget>> {
    let (mut profiles, denied) = {
        let config = engine.config();
        let live = engine.live();
        if config.servers.len() != live.len() || (restricted && !config.cli_allow_risky) {
            return Err(STALE);
        }
        let denied = config
            .servers
            .iter()
            .filter(|s| s.endpoint.is_empty() || (restricted && !ipc::controls(s)))
            .map(|s| s.endpoint.clone())
            .collect::<HashSet<_>>();
        (
            config
                .servers
                .iter()
                .zip(live.iter())
                .map(|(s, l)| ProfileTarget::capture(s, Some(l), eos))
                .collect::<Vec<_>>(),
            denied,
        )
    };
    let cluster = profiles
        .iter()
        .find(|p| p.endpoint == endpoint)
        .ok_or(STALE)?
        .cluster_id
        .trim()
        .to_owned();
    let included = |p: &ProfileTarget| cluster.is_empty() || p.cluster_id.trim().eq_ignore_ascii_case(&cluster);
    for other in profiles.iter().filter(|p| !included(p)) {
        if other.invalid_cluster_id
            || other.run_resolution_error.is_some()
            || profiles.iter().filter(|p| included(p)).any(|p| {
                [&other.active_saves, &other.configured_saves]
                    .into_iter()
                    .flatten()
                    .any(|dir| p.active_saves.as_ref().is_some_and(|ours| same_folder(ours, dir)))
                    || [&other.active_cluster_dir, &other.configured_cluster_dir]
                        .into_iter()
                        .flatten()
                        .any(|dir| p.active_cluster_dir.as_ref().is_some_and(|ours| same_folder(ours, dir)))
            })
        {
            return Err(STALE);
        }
    }
    profiles.retain(included);
    if profiles.iter().any(|p| denied.contains(&p.endpoint)) {
        return Err(STALE);
    }
    Ok(profiles)
}

pub(super) fn candidate_revision(
    engine: &Engine,
    c: &BackupCandidate,
    scanned: &[ProfileTarget],
    live: &[LiveFinding],
    restricted: bool,
) -> Option<String> {
    if !matches!(c.source, CandidateSource::WorldBackup) {
        return None;
    }
    let profile = scanned.iter().find(|p| p.endpoint == c.endpoint)?;
    let (_, receipt) = crate::web::recovery::verified(engine, &c.endpoint, &c.map, profile.active_backups.as_deref()?, &c.archive_name)?;
    let eos = c.entry_name.strip_suffix(".arkprofile")?;
    let scope = affected(engine, &c.endpoint, eos, restricted).ok()?;
    let profiles = scope.as_slice();
    if profiles.iter().any(|p| {
        p.live_state != State::Stopped
            || !scanned.iter().any(|s| {
                s.endpoint == p.endpoint
                    && s.active_saves == p.active_saves
                    && s.active_cluster_dir == p.active_cluster_dir
                    && s.live_state == State::Stopped
            })
    }) {
        return None;
    }
    let (digest, _) = evidence(profiles, live, &c.endpoint, &c.entry_name).ok()?;
    Some(revision(
        &receipt,
        profile,
        &c.archive_name,
        &c.entry_name,
        c.entry_size,
        c.profile_crc32,
        &digest,
    ))
}

pub(in crate::host::api) struct Reviewed {
    pub revision: String,
    pub replaces: bool,
    pub crc: u32,
    pub endpoints: Vec<String>,
    entry: String,
    name: String,
    endpoint: String,
    map: String,
    saves: PathBuf,
    archive: PathBuf,
    stamp: backup::ArchiveStamp,
    size: u64,
    restricted: bool,
}

impl Reviewed {
    pub fn capture(engine: &Engine, endpoint: &str, name: &str, entry: &str, restricted: bool, reserved: bool) -> Checked<Self> {
        let eos = entry
            .strip_suffix(".arkprofile")
            .filter(|id| valid_id(id))
            .ok_or(STALE)?
            .to_ascii_lowercase();
        let profiles = affected(engine, endpoint, &eos, restricted)?;
        let expected = if reserved { State::Busy } else { State::Stopped };
        if profiles.iter().any(|p| p.live_state != expected) {
            return Err(STALE);
        }
        let target = profiles.iter().find(|p| p.endpoint == endpoint).ok_or(STALE)?;
        let dir = target.active_backups.as_deref().ok_or(STALE)?;
        if !matches!(open_scan_dir(dir, target.backup_base.as_deref()), ScanDir::Readable(_)) {
            return Err(STALE);
        }
        let (file, receipt) = crate::web::recovery::verified(engine, endpoint, &target.map, dir, name).ok_or(VERIFY)?;
        let stamp = backup::ArchiveStamp::read(&file).map_err(|_| VERIFY)?;
        let (size, crc) = {
            let mut zip = backup::checked_zip(file).map_err(|_| VERIFY)?;
            let member = zip.by_name(entry).map_err(|_| STALE)?;
            if !(1..=MAX_PROFILE_VERIFY_BYTES).contains(&member.size()) || !member.is_file() {
                return Err(STALE);
            }
            (member.size(), member.crc32())
        };
        let deadline = Instant::now() + INVESTIGATE_TIMEOUT;
        let (mut timeout, mut truncated) = (false, false);
        let (mut live, mut transfers, mut issues) = (vec![], vec![], vec![]);
        for group in deduplicate_roots(profiles.iter().filter_map(|p| Some((p.active_saves.clone()?, p)))) {
            scan_save_root(
                &group,
                &format!("{eos}.arkprofile"),
                &format!("{eos}.profilebak"),
                deadline,
                &mut timeout,
                &mut live,
                &mut 0,
                &mut truncated,
                &mut issues,
            );
        }
        for group in deduplicate_roots(profiles.iter().filter_map(|p| Some((p.active_cluster_dir.clone()?, p)))) {
            scan_cluster_root(&group, &eos, deadline, &mut timeout, &mut transfers, &mut truncated, &mut issues);
        }
        if timeout || truncated || !issues.is_empty() || !transfers.is_empty() || Instant::now() >= deadline {
            return Err(STALE);
        }
        let (digest, replaces) = evidence(&profiles, &live, endpoint, entry)?;
        Ok(Self {
            revision: revision(&receipt, target, name, entry, size, crc, &digest),
            replaces,
            crc,
            size,
            stamp,
            restricted,
            entry: entry.into(),
            name: name.into(),
            endpoint: endpoint.into(),
            map: target.map.clone(),
            saves: target.active_saves.clone().ok_or(STALE)?,
            archive: dir.join(name),
            endpoints: profiles.iter().map(|p| p.endpoint.clone()).collect(),
        })
    }

    pub fn execute(self, engine: &Arc<Engine>, access: RecoveryAccess) -> std::result::Result<String, String> {
        let affected = self.endpoints.iter().map(String::as_str).collect::<Vec<_>>();
        let held = engine.reserve_survivor_restore(&self.endpoint, &self.entry, &affected, access)?;
        if held.targets.map != self.map || held.targets.owner != self.endpoint || held.targets.saves != self.saves {
            return Err(STALE.into());
        }
        let file = self.stamp.reopen(&self.archive).map_err(|_| STALE)?;
        let now = Self::capture(engine, &self.endpoint, &self.name, &self.entry, self.restricted, true)?;
        if now.revision != self.revision || now.stamp != self.stamp {
            return Err(STALE.into());
        }
        backup::restore_survivor(
            file,
            &held.targets,
            &self.entry,
            self.size,
            self.crc,
            engine.survivor_map_keys(&affected)?,
        )
        .map_err(|_| "The player couldn't be restored. Check the host log before you try again.")?;
        Ok("One player restored. Check again, then check in game. Only use Undo while all maps are stopped.".into())
    }
}
