//! Small, newest-first listings for the read-only player investigation.
//! Apply the budget while iterating, before collecting or sorting a whole share.
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Missing leaf folders are normal before a map has saved or received a transfer.
/// A missing base means we cannot tell whether the server has any live copies.
/// Call on the worker, outside the engine locks.
pub(crate) fn coverage_problem(install: &Path, saves: Option<&Path>, cluster: Option<&Path>) -> Option<&'static str> {
    let available = |path: &Path| {
        crate::paths::reachable(path) && fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !crate::paths::is_reparse(&m))
    };
    if saves.is_none() {
        return Some("Could not identify the active save folder. Check the map and save directory options.");
    }
    if !available(install) {
        return Some("The server installation folder is missing or inaccessible.");
    }
    // cluster_transfer_dir always appends clusters/<cluster ID> to the base.
    if cluster.is_some_and(|dir| !dir.ancestors().nth(2).is_some_and(available)) {
        return Some("The cluster base folder is missing or inaccessible.");
    }
    None
}

/// Out-of-scope profiles contribute ownership evidence only. Never name them in a report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BackupClaims {
    roots: Vec<[Option<PathBuf>; 2]>,
    unresolved: bool,
}

pub(crate) fn backup_claims(servers: &[crate::config::Server], live: &[crate::engine::Live]) -> BackupClaims {
    let root = |s: &crate::config::Server| (!s.folder.trim().is_empty() || !s.backup_dir.trim().is_empty()).then(|| s.backups_dir());
    let mut unresolved = false;
    let roots = servers
        .iter()
        .enumerate()
        .map(|(i, server)| {
            let active = live
                .get(i)
                .and_then(|entry| match crate::engine::active_data_profile(server, entry) {
                    Ok(active) => active,
                    Err(_) => {
                        unresolved = true;
                        None
                    }
                });
            [root(server), active.as_ref().and_then(root)]
        })
        .collect();
    BackupClaims { roots, unresolved }
}

impl BackupClaims {
    pub(crate) fn unique_owner(&self, path: &Path) -> bool {
        !self.unresolved
            && self
                .roots
                .iter()
                .filter(|roots| roots.iter().flatten().any(|root| crate::engine::same_folder(root, path)))
                .take(2)
                .count()
                == 1
    }
}

pub(crate) struct Listing<T> {
    pub files: BTreeMap<(T, PathBuf), u64>,
    pub unreadable: bool,
    pub symlink: bool,
    pub truncated: bool,
    pub stopped: bool,
}

pub(crate) fn newest<T: Ord>(
    entries: fs::ReadDir,
    max_entries: usize,
    keep: usize,
    stop: impl Fn() -> bool,
    stamp: impl Fn(&Path) -> Option<T>,
) -> Listing<T> {
    let mut out = Listing {
        files: BTreeMap::new(),
        unreadable: false,
        symlink: false,
        truncated: false,
        stopped: false,
    };
    let mut entries = entries.enumerate();
    loop {
        if stop() {
            out.stopped = true;
            break;
        }
        let Some((index, entry)) = entries.next() else { break };
        if index >= max_entries {
            out.truncated = true;
            break;
        }
        let Ok(entry) = entry else {
            out.unreadable = true;
            continue;
        };
        let path = entry.path();
        let Some(at) = stamp(&path) else { continue };
        if stop() {
            out.stopped = true;
            break;
        }
        match fs::symlink_metadata(&path) {
            Ok(meta) if crate::paths::is_reparse(&meta) => out.symlink = true,
            Ok(meta) if meta.is_file() && meta.len() > 0 => {
                out.files.insert((at, path), meta.len());
                if out.files.len() > keep {
                    out.files.pop_first();
                    out.truncated = true;
                }
            }
            _ => out.unreadable = true,
        }
    }
    out.stopped |= stop();
    out
}

pub(crate) fn check_name(name: &str, total: &mut usize) -> io::Result<()> {
    *total = total.saturating_add(name.len());
    if name.len() > 1024 || *total > 64 * 1024 * 1024 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Archive entry name budget exceeded"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zip_name_limits_are_in_bytes_and_cumulative() {
        let mut bytes = 64 * 1024 * 1024 - 1024;
        check_name(&"a".repeat(1024), &mut bytes).unwrap();
        assert!(check_name("a", &mut bytes).is_err());
        assert!(check_name(&"é".repeat(513), &mut 0).is_err());
    }

    #[test]
    fn newest_is_bounded_during_listing_and_honours_stop() {
        let dir = crate::paths::own_dir("investigation-listing-limits");
        for i in 1..=4 {
            fs::write(dir.join(i.to_string()), b"data").unwrap();
        }
        let scan = |limit, stopped| {
            newest(
                fs::read_dir(&*dir).unwrap(),
                limit,
                2,
                || stopped,
                |p| p.file_name()?.to_str()?.parse::<usize>().ok(),
            )
        };
        let listing = scan(4, false);
        assert!(listing.truncated);
        assert_eq!(listing.files.keys().map(|(n, _)| *n).collect::<Vec<_>>(), [3, 4]);
        assert_eq!(scan(1, false).files.len(), 1);
        assert!(scan(4, true).stopped);
        assert!(scan(4, true).files.is_empty());
    }
}
