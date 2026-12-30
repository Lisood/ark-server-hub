//! Saved settings: one JSON file in the user's app data folder.
use crate::events::{self, EventRule};
use crate::schedule::ALL_DAYS;
use crate::webhooks::AlertRule;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::{fs, io, path::PathBuf};

const HISTORY_LIMIT: usize = 1000;
pub(crate) const COPIES_FOLDER: &str = "settings-history";
const COPY_STAMP: &str = "%Y%m%d-%H%M%S";
const COPY_GAP_HOURS: i64 = 1;
const COPIES_KEPT: usize = 72;
fn version_snapshot(writer: &str) -> String {
    format!("config.before-{writer}.json")
}
const SETTINGS_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Serialize primary writes and remember the fingerprints already written by this process.
static SETTINGS_WRITES: std::sync::Mutex<BTreeMap<PathBuf, u64>> = std::sync::Mutex::new(BTreeMap::new());
/// A copy waiting to replace the settings the next time the app opens.
const STAGED_FILE: &str = "config.restore.json";
/// Beside the staged restore when it was called off but couldn't be deleted: the next start drops it unapplied.
const CANCELLED_FILE: &str = "config.restore.cancelled";
/// A settings file this big has gone wrong, and reading it could stall the app.
pub(crate) const MAX_SETTINGS: u64 = 157_286_400;
/// Said of settings that big, which are never written.
const TOO_LARGE: &str = "settings are too large to reopen; no settings files were replaced";

/// The folder a file is in, this one for a bare name.
fn folder_of(file: &Path) -> &Path {
    file.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."))
}

fn add_problem(problem: &mut Option<String>, note: String) {
    match problem {
        Some(text) => {
            text.push(' ');
            text.push_str(&note);
        }
        None => *problem = Some(note),
    }
}

fn is_unreadable_copy(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("config.unreadable-") && n.ends_with(".json"))
}

/// An earlier copy of the app's settings.
pub struct SavedSettings {
    pub path: PathBuf,
    pub when: chrono::NaiveDateTime,
    pub servers: usize,
    pub size: u64,
}

pub(crate) fn stamped(name: &str, prefix: &str) -> Option<(chrono::NaiveDateTime, u32)> {
    let text = name.strip_prefix(prefix)?.strip_suffix(".json")?;
    let at = chrono::NaiveDateTime::parse_from_str(text.get(..15)?, COPY_STAMP).ok()?;
    let suffix = text.get(15..)?;
    let number = if suffix.is_empty() {
        1
    } else {
        let digits = suffix.strip_prefix('-')?;
        let number: u32 = digits.parse().ok()?;
        if number < 2 || digits != number.to_string() {
            return None;
        }
        number
    };
    Some((at, number))
}

/// Copies in `folder`, newest first. On Linux a `folder` that is a link counts as holding none.
fn copies_in(folder: &Path) -> Vec<(PathBuf, chrono::NaiveDateTime)> {
    let mut found: Vec<_> = History::entries(folder)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            if !entry.file_type().ok()?.is_file() {
                return None;
            }
            Some((folder.join(entry.file_name()), stamped(entry.file_name().to_str()?, "config-")?))
        })
        .collect();
    found.sort_by_key(|(_, key)| std::cmp::Reverse(*key));
    found.into_iter().map(|(path, (at, _))| (path, at)).collect()
}

/// Moves an unusable settings file out of the way, keeping it.
fn set_aside(target: &Path) -> io::Result<()> {
    let stamp = chrono::Local::now().format(COPY_STAMP);
    unique_snapshot(target, &format!("config.bad-{stamp}"), |aside| {
        publish_file(target, aside, false, true)
    })?;
    prune_set_aside(target);
    Ok(())
}

/// Copies a settings file holding secrets this Windows user can't decrypt, as the next save
/// writes them blank, and says what happened. Never pruned: it's the only place they still are.
/// A copy already holding the same file is reused, so opening the app again doesn't pile them up.
/// `source` is the file that was parsed (the settings, the spare or a history copy), and the keeping
/// copy goes beside `target`, the settings file, whichever it was.
/// The bool says whether the copy is safely kept. When it isn't, the caller must not save, as that could
/// blank the only copy of the secrets.
fn keep_unreadable(source: &Path, target: &Path) -> (String, bool) {
    let kept = fs::read(source).and_then(|bytes| {
        let folder = folder_of(target);
        let same = |path: &Path| {
            fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() == bytes.len() as u64)
                && fs::read(path).is_ok_and(|held| held == bytes)
        };
        if let Some(found) = fs::read_dir(folder)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .find(|path| is_unreadable_copy(path) && same(path))
        {
            return Ok(found);
        }
        let stamp = chrono::Local::now().format(COPY_STAMP);
        #[cfg(test)]
        if tests::KEEP_FAILS.with(std::cell::Cell::get) {
            return Err(io::Error::other("the disk is full"));
        }
        unique_snapshot(target, &format!("config.unreadable-{stamp}"), |kept| {
            atomic_write_mode(kept, false, |file| file.write_all(&bytes))
        })
    });
    #[cfg(target_os = "linux")]
    let lost = "Some saved secrets or waiting edits could not be read. They may need the original sealing key or may be damaged.";
    #[cfg(not(target_os = "linux"))]
    let lost = "Some saved secrets or waiting edits could not be read. They may be damaged or protected by a different Windows account.";
    match kept {
        Ok(kept) => {
            let name = kept.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            #[cfg(target_os = "linux")]
            let text = format!("{lost} Your original settings are kept as {name} in the same folder. Restore the original sealing key with `ark-server-hubctl secrets import-key FILE`, or enter those secrets again. If the key file itself is gone, first start a new one with `ark-server-hubctl secrets new-key`.");
            #[cfg(not(target_os = "linux"))]
            let text = format!("{lost} Your original settings are kept as {name} in the same folder. If they are protected rather than damaged, use the Windows account and PC that saved them.");
            (text, true)
        }
        Err(error) => {
            crate::engine::write_app_log(
                "app",
                &format!("The settings file with unreadable secrets couldn't be copied: {error}"),
            );
            (format!("{lost} A copy of your settings file as it was couldn't be kept, so nothing is saved in this session, to keep them from being lost for good. Free some disk space or fix the folder's permissions, then open the app again."), false)
        }
    }
}

/// Keeps the five newest set-aside files. Only generated names are eligible for removal.
fn prune_set_aside(target: &Path) {
    const KEPT: usize = 5;
    let folder = folder_of(target);
    let mut found: Vec<_> = fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| Some((stamped(entry.file_name().to_str()?, "config.bad-")?, entry.path())))
        .collect();
    found.sort_by_key(|(key, _)| std::cmp::Reverse(*key));
    for (_, old) in found.into_iter().skip(KEPT) {
        let _ = fs::remove_file(old);
    }
}

/// Keeps a dated copy of the settings file, at most one per gap unless `always`. Only `always`
/// keeps a damaged file, as that's what a restore is about to replace.
fn keep_copy(target: &Path, now: chrono::NaiveDateTime, always: bool) -> io::Result<()> {
    let folder = target.with_file_name(COPIES_FOLDER);
    // Copies dated after `now` come from a clock that was later set back. They're left alone, and
    // neither count as recent nor push the new copy out of the kept ones.
    let recent = copies_in(&folder)
        .iter()
        .find(|(_, at)| *at <= now)
        .is_some_and(|(_, at)| now - *at < chrono::TimeDelta::hours(COPY_GAP_HOURS));
    if !always && (recent || Config::parse(target).is_none()) {
        return Ok(());
    }
    let history = History::open(target, true)?;
    let bytes = fs::read(target)?;
    // A forced recovery point may be the only copy of a damaged or undecipherable file.
    // Ordinary history and spares never generate additional plaintext copies on migration.
    let bytes = if always { bytes } else { protect_snapshot(bytes)? };
    let _published = unique_snapshot(&folder.join("config.json"), &format!("config-{}", now.format(COPY_STAMP)), |copy| {
        history.publish(copy, &bytes, false, None)
    })?;
    #[cfg(feature = "desktop")]
    if !always {
        crate::offsite::after_history(&_published);
    }
    for (old, _) in copies_in(&folder).iter().filter(|(_, at)| *at <= now).skip(COPIES_KEPT) {
        let _ = history.remove(old);
    }
    Ok(())
}

/// Checks bytes read back before they are published.
type CheckBytes<'a> = dyn Fn(&[u8]) -> io::Result<()> + 'a;

/// The settings-history folder beside a settings file. On Linux it is held through a descriptor
/// opened without following links, so a link by its name never carries copies, which hold
/// secrets, or deletions anywhere else.
struct History {
    #[cfg(target_os = "linux")]
    dir: std::os::fd::OwnedFd,
}

impl History {
    #[cfg(target_os = "linux")]
    fn open_folder(folder: &Path, create: bool) -> io::Result<Self> {
        use std::os::fd::AsFd;
        let (parent, name) = crate::linux::fs::open_parent(folder)?;
        Ok(Self {
            dir: crate::linux::fs::child_dir(parent.as_fd(), name, create)?,
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn open_folder(folder: &Path, create: bool) -> io::Result<Self> {
        if create {
            fs::create_dir_all(folder)?;
        }
        Ok(Self {})
    }

    fn open(target: &Path, create: bool) -> io::Result<Self> {
        Self::open_folder(&target.with_file_name(COPIES_FOLDER), create)
    }

    #[cfg(target_os = "linux")]
    fn entries(folder: &Path) -> io::Result<Vec<fs::DirEntry>> {
        use std::os::fd::AsFd;
        crate::linux::fs::entries(Self::open_folder(folder, false)?.dir.as_fd())
    }

    #[cfg(not(target_os = "linux"))]
    fn entries(folder: &Path) -> io::Result<Vec<fs::DirEntry>> {
        Ok(fs::read_dir(folder)?.flatten().collect())
    }

    /// Writes `copy`, a file in this folder, as a new name or with `replace` over the old one. `verify`
    /// sees the bytes read back before they are published.
    #[cfg(target_os = "linux")]
    fn publish(&self, copy: &Path, bytes: &[u8], replace: bool, verify: Option<&CheckBytes<'_>>) -> io::Result<()> {
        use std::os::fd::AsFd;
        let name = copy.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        crate::linux::fs::publish_at(self.dir.as_fd(), name, bytes, 0o600, replace, |written| {
            verify.map_or(Ok(()), |verify| verify(written))
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn publish(&self, copy: &Path, bytes: &[u8], replace: bool, verify: Option<&CheckBytes<'_>>) -> io::Result<()> {
        match verify {
            None => atomic_write_mode(copy, replace, |file| file.write_all(bytes)),
            Some(verify) => atomic_write_checked(copy, replace, |file| file.write_all(bytes), |staged| verify(&fs::read(staged)?)),
        }
    }

    /// Whether `copy` is a file in this folder holding just `bytes`.
    #[cfg(target_os = "linux")]
    fn holds(&self, copy: &Path, bytes: &[u8]) -> bool {
        use std::os::fd::AsFd;
        let Some(name) = copy.file_name() else { return false };
        let mut held = Vec::new();
        crate::linux::fs::open_regular(self.dir.as_fd(), Path::new(name))
            .and_then(|mut file| io::Read::read_to_end(&mut file, &mut held))
            .is_ok_and(|_| held == bytes)
    }

    #[cfg(not(target_os = "linux"))]
    fn holds(&self, copy: &Path, bytes: &[u8]) -> bool {
        fs::symlink_metadata(copy).is_ok_and(|meta| meta.is_file()) && fs::read(copy).is_ok_and(|held| held == bytes)
    }

    #[cfg(target_os = "linux")]
    fn remove(&self, copy: &Path) -> io::Result<()> {
        use std::os::fd::AsFd;
        crate::linux::fs::unlink_at(self.dir.as_fd(), copy.file_name().ok_or(io::ErrorKind::InvalidInput)?)
    }

    #[cfg(not(target_os = "linux"))]
    fn remove(&self, copy: &Path) -> io::Result<()> {
        fs::remove_file(copy)
    }
}

fn settings_document(bytes: &[u8]) -> io::Result<serde_json::Map<String, serde_json::Value>> {
    Ok(serde_json::from_str(&crate::ini::decode_checked(bytes)?)?)
}

/// The rollback point lives outside dated rotation, one per older writer, so a second upgrade keeps the
/// first one's (legacy files have no stamp: "legacy"). Only a newly verified snapshot replaces its own.
fn keep_version_snapshot(target: &Path, source: &[u8]) -> io::Result<()> {
    let keep = || -> io::Result<()> {
        let doc = settings_document(source)?;
        let writer = match doc.get("settings_last_writer") {
            None => "legacy",
            Some(writer) if writer.as_str() == Some(SETTINGS_VERSION) => return Ok(()),
            Some(writer) => writer
                .as_str()
                .filter(|w| w.len() <= 64 && !w.is_empty() && w.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b)))
                .unwrap_or("unknown"),
        };
        let history = History::open(target, true)?;
        let snapshot = target.with_file_name(COPIES_FOLDER).join(version_snapshot(writer));
        // A failed primary write can retry with the verified snapshot of those same bytes.
        if history.holds(&snapshot, source) {
            return Ok(());
        }
        let verify = |written: &[u8]| {
            if written != source {
                return Err(io::Error::other("the snapshot differs from the original settings"));
            }
            settings_document(written)?;
            Ok(())
        };
        history.publish(&snapshot, source, true, Some(&verify))
    };
    keep().map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("A verified settings snapshot couldn't be kept, so the settings weren't replaced: {error}"),
        )
    })
}

fn protect_snapshot(bytes: Vec<u8>) -> io::Result<Vec<u8>> {
    #[cfg(test)]
    tests::SNAPSHOTS_PARSED.with(|parsed| parsed.set(parsed.get() + 1));
    let mut doc: serde_json::Value = serde_json::from_str(&crate::ini::decode_checked(&bytes)?)?;
    let Some(servers) = doc.get_mut("servers").and_then(serde_json::Value::as_array_mut) else {
        return Ok(bytes);
    };
    #[cfg(target_os = "linux")]
    let Some(snapshot_key) = crate::secure::linux_key(false) else {
        return Ok(bytes);
    };
    let mut changed = false;
    let protect = |slot: &mut serde_json::Value, endpoint: &str, field: &str| -> io::Result<bool> {
        let Some(text) = slot
            .as_str()
            .filter(|text| !text.is_empty() && !crate::secure::is_linux_sealed(text))
        else {
            return Ok(false);
        };
        #[cfg(target_os = "linux")]
        if crate::secure::is_dpapi_sealed(text.trim_start_matches('\u{FEFF}').trim()) {
            return Ok(false);
        }
        let profile = Some(endpoint).filter(|endpoint| !endpoint.is_empty());
        let plain = if field == "pending_files" {
            open_legacy_waiting_file(text.to_owned(), profile).ok_or_else(|| io::Error::other("a legacy waiting file could not be read"))?
        } else {
            text.to_owned()
        };
        #[cfg(target_os = "linux")]
        let sealed = if field == "pending_files" {
            crate::secure::seal_pending_file_with_linux_key(&snapshot_key, endpoint, &plain)
        } else {
            snapshot_key.seal_tagged(endpoint, field, &plain).ok()
        };
        #[cfg(not(target_os = "linux"))]
        let sealed = if field == "pending_files" {
            crate::secure::seal_pending_file_at(profile, &plain)
        } else {
            crate::secure::seal_tagged_at(profile, field, &plain)
        };
        *slot = sealed.ok_or_else(|| io::Error::other("a legacy secret could not be protected"))?;
        Ok(true)
    };
    for server in servers {
        let endpoint = server
            .get("endpoint")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        #[cfg(target_os = "linux")]
        let endpoint = if endpoint.is_empty() { new_id() } else { endpoint };
        let mut protected = false;
        for name in ["rcon_password", "server_password"] {
            if let Some(slot) = server.get_mut(name) {
                protected |= protect(slot, &endpoint, name)?;
            }
        }
        for (field, at) in [("pending_files", 1usize), ("pending_ini", 3)] {
            if let Some(rows) = server.get_mut(field).and_then(serde_json::Value::as_array_mut) {
                for row in rows {
                    if let Some(slot) = row.get_mut(at) {
                        protected |= protect(slot, &endpoint, field)?;
                    }
                }
            }
        }
        #[cfg(target_os = "linux")]
        if protected {
            server["endpoint"] = endpoint.into();
        }
        changed |= protected;
    }
    if !changed {
        return Ok(bytes);
    }
    let updated = serde_json::to_vec(&doc)?;
    if updated.len() as u64 >= MAX_SETTINGS {
        return Err(io::Error::other("the protected settings copy would be too large to reopen"));
    }
    Ok(updated)
}

/// A port that can't work goes back to its default, as the rest of the file is still good.
fn saved_port(value: &serde_json::Value, lowest: u64, default: u16) -> u16 {
    let number = crate::arkasm_db::uint(value);
    number
        .filter(|port| *port >= lowest)
        .and_then(|port| u16::try_from(port).ok())
        .unwrap_or_else(|| {
            crate::engine::write_app_log("app", &format!("The saved port {value} isn't valid, so {default} is being used."));
            default
        })
}

fn game_port<'de, D: serde::Deserializer<'de>>(from: D) -> Result<u16, D::Error> {
    Ok(saved_port(&serde_json::Value::deserialize(from)?, 1, 7777))
}

fn rcon_port<'de, D: serde::Deserializer<'de>>(from: D) -> Result<u16, D::Error> {
    Ok(saved_port(&serde_json::Value::deserialize(from)?, 0, 27020))
}

fn finite(value: &serde_json::Value) -> Option<f32> {
    value.as_f64().map(|number| number as f32).filter(|number| number.is_finite())
}

/// A number JSON can't hold is saved as null, and the rest of the file is still good.
fn saved_scale<'de, D: serde::Deserializer<'de>>(from: D) -> Result<f32, D::Error> {
    Ok(finite(&serde_json::Value::deserialize(from)?).unwrap_or(1.0))
}

/// As `saved_scale`, for the window's size and place.
fn saved_pair<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Option<[f32; 2]>, D::Error> {
    let value = serde_json::Value::deserialize(from)?;
    let Some([a, b]) = value.as_array().map(Vec::as_slice) else {
        return Ok(None);
    };
    Ok(finite(a).zip(finite(b)).map(|(a, b)| [a, b]))
}

/// The only file names ever allowed in queued INI writes (both on disk and at replay).
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum WaitingIni {
    #[serde(rename = "Game.ini")]
    Game,
    #[serde(rename = "GameUserSettings.ini")]
    User,
}

#[derive(Clone, Copy)]
pub(crate) enum ManagedPassword {
    Admin,
    Join,
}

impl ManagedPassword {
    pub(crate) fn for_ini(file: &str, section: &str, key: &str) -> Option<Self> {
        if file != WaitingIni::User.name()
            || section.contains(['\r', '\n', '\0'])
            || key.contains(['\r', '\n', '\0'])
            || !section.trim().eq_ignore_ascii_case("ServerSettings")
        {
            return None;
        }
        let key = key.trim();
        if key.eq_ignore_ascii_case("ServerAdminPassword") {
            Some(Self::Admin)
        } else if key.eq_ignore_ascii_case("ServerPassword") {
            Some(Self::Join)
        } else {
            None
        }
    }

    fn canonical_key(self) -> &'static str {
        match self {
            Self::Admin => "ServerAdminPassword",
            Self::Join => "ServerPassword",
        }
    }

    pub(crate) fn set(self, server: &mut Server, value: String) -> bool {
        let password = match self {
            Self::Admin => &mut server.rcon_password,
            Self::Join => &mut server.server_password,
        };
        let changed = *password != value;
        *password = value;
        let changed = server.password_set(match self {
            Self::Admin => "rcon_password",
            Self::Join => "server_password",
        }) || changed;
        let before = server.pending_ini.len();
        server.retain_pending_ini(|[file, section, key, _]| {
            !matches!(
                (self, Self::for_ini(file, section, key)),
                (Self::Admin, Some(Self::Admin)) | (Self::Join, Some(Self::Join))
            )
        });
        changed || before != server.pending_ini.len()
    }
}

fn credential_location<'a>(file: &str, section: &'a str, key: &'a str) -> (&'a str, &'a str) {
    match ManagedPassword::for_ini(file, section, key) {
        Some(password) => ("ServerSettings", password.canonical_key()),
        None => (section, key),
    }
}

impl WaitingIni {
    pub(crate) fn parse(name: &str) -> Option<Self> {
        match name {
            "Game.ini" => Some(Self::Game),
            "GameUserSettings.ini" => Some(Self::User),
            _ => None,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Game => "Game.ini",
            Self::User => "GameUserSettings.ini",
        }
    }
}

/// The rows `open` can read. One it can't is left out and noted, as the rest of the file must still load.
fn readable_rows<'de, D: serde::Deserializer<'de>, T>(
    from: D,
    mut open: impl FnMut(serde_json::Value) -> Option<T>,
) -> Result<Vec<T>, D::Error> {
    let serde_json::Value::Array(rows) = serde_json::Value::deserialize(from)? else {
        crate::secure::unreadable_value();
        return Ok(Vec::new());
    };
    Ok(rows
        .into_iter()
        .filter(|row| *row != hold_mark())
        .filter_map(|row| {
            let opened = open(row);
            if opened.is_none() {
                crate::secure::unreadable_value();
            }
            opened
        })
        .collect())
}

/// Old versions wrote plaintext INIs and later untagged hex DPAPI. Accept legacy plaintext only
/// if it looks like an INI, not arbitrary text that could be a damaged ciphertext.
fn open_legacy_waiting_file(text: String, profile: Option<&str>) -> Option<String> {
    use crate::secure::DPAPI_HEADER;

    let trimmed = text.trim_start_matches('\u{FEFF}').trim();
    if crate::secure::is_linux_sealed(trimmed) {
        return crate::secure::unseal_at(profile, "pending_files", trimmed);
    }
    if !trimmed.is_empty()
        && (trimmed.bytes().all(|b| b.is_ascii_hexdigit())
            || trimmed
                .get(..DPAPI_HEADER.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(DPAPI_HEADER)))
    {
        return crate::secure::unseal(trimmed);
    }
    // A single '=' introduced in the hex header otherwise makes the blob look like Key=Value.
    // Match the DPAPI header rather than rejecting genuine sectionless settings with hex names.
    let damaged_header = trimmed.split_once('=').is_some_and(|(before, after)| {
        let header = DPAPI_HEADER.as_bytes();
        let at = before.len();
        if at >= header.len() || !before.as_bytes().eq_ignore_ascii_case(&header[..at]) || !after.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
        // Whether '=' replaced a digit or was inserted before it.
        [&header[at + 1..], &header[at..]].into_iter().any(|tail| {
            after
                .as_bytes()
                .get(..tail.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(tail))
        })
    });
    if damaged_header {
        return None;
    }
    let mut ini_evidence = false;
    (!trimmed.contains('\0')
        && trimmed.lines().all(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with([';', '#']) {
                return true;
            }
            let setting = (line.starts_with('[') && line.ends_with(']') && line.len() > 2)
                || line.split_once('=').is_some_and(|(key, _)| {
                    let key = key.trim();
                    !key.is_empty() && !key.starts_with('[') && !key.contains(char::is_whitespace)
                });
            ini_evidence |= setting;
            setting
        })
        && ini_evidence)
        .then_some(text)
}

/// Waiting files can hold credentials such as the spectator password.
fn sealed_files<S: serde::Serializer>(files: &[[String; 2]], to: S) -> Result<S::Ok, S::Error> {
    use serde::ser::{Error, SerializeSeq};
    let mut list = to.serialize_seq(Some(files.len()))?;
    for [name, text] in files {
        if let Some(raw) = crate::secure::kept(text) {
            list.serialize_element(&raw)?;
            continue;
        }
        let file = WaitingIni::parse(name).ok_or_else(|| S::Error::custom("invalid waiting settings filename"))?;
        let sealed = crate::secure::with_current_endpoint(|profile| crate::secure::seal_pending_file_at(profile, text))
            .ok_or_else(|| S::Error::custom(crate::secure::seal_failure("could not encrypt a waiting settings file")))?;
        list.serialize_element(&(file, sealed))?;
    }
    list.end()
}

fn opened_files<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Vec<[String; 2]>, D::Error> {
    // Bound standalone Server reads too. Refuse the whole document on overflow rather
    // than quietly removing a draft from the next save.
    let mut remaining = MAX_SETTINGS;
    let mut overflow = false;
    let files = crate::secure::with_current_endpoint(|profile| {
        readable_rows(from, |row| {
            if overflow {
                return None;
            }
            let file = opened_file(&row, profile)?;
            if !take_draft_bytes(&mut remaining, &file) {
                overflow = true;
                return None;
            }
            Some(file)
        })
    })?;
    if overflow {
        return Err(serde::de::Error::custom(TOO_LARGE));
    }
    Ok(files)
}

fn opened_file(row: &serde_json::Value, profile: Option<&str>) -> Option<[String; 2]> {
    let [file, text] = row.as_array()?.as_slice() else { return None };
    let file = WaitingIni::parse(file.as_str()?)?;
    let opened = match text.as_str() {
        // The legacy writer saved an emptied file this way, and wrote a blank for nothing else.
        Some("") => Some(String::new()),
        Some(text) => open_legacy_waiting_file(text.to_owned(), profile),
        None => crate::secure::open_pending_file_at(profile, text),
    };
    Some([file.name().into(), opened?])
}

fn sealed_entries<S: serde::Serializer>(entries: &[[String; 4]], to: S) -> Result<S::Ok, S::Error> {
    use serde::ser::{Error, SerializeSeq};
    let mut list = to.serialize_seq(Some(entries.len()))?;
    for [name, section, key, value] in entries {
        if let Some(raw) = crate::secure::kept(value) {
            list.serialize_element(&raw)?;
            continue;
        }
        let file = WaitingIni::parse(name).ok_or_else(|| S::Error::custom("invalid waiting settings filename"))?;
        let (section, key) = credential_location(name, section, key);
        let sealed = crate::secure::with_current_endpoint(|profile| crate::secure::seal_tagged_at(profile, "pending_ini", value))
            .ok_or_else(|| S::Error::custom(crate::secure::seal_failure("could not encrypt a waiting settings edit")))?;
        list.serialize_element(&(file, section, key, sealed))?;
    }
    list.end()
}

fn opened_entries<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Vec<[String; 4]>, D::Error> {
    crate::secure::with_current_endpoint(|profile| readable_rows(from, |row| opened_entry(&row, profile)))
}

/// Stands among the saved waiting edits of a server held for something that is gone from the settings. A legacy reader knows no
/// hold and would start it open, but it loads no settings with an edit it can't read.
fn hold_mark() -> serde_json::Value {
    serde_json::json!({"held": true})
}

fn opened_entry(row: &serde_json::Value, profile: Option<&str>) -> Option<[String; 4]> {
    let [file, section, key, value] = row.as_array()?.as_slice() else {
        return None;
    };
    let file = WaitingIni::parse(file.as_str()?)?;
    let (section, key) = credential_location(file.name(), section.as_str()?, key.as_str()?);
    let value = match value.as_str() {
        Some(text) if crate::secure::is_linux_sealed(text) => crate::secure::unseal_at(profile, "pending_ini", text)?,
        #[cfg(target_os = "linux")]
        Some(text) if crate::secure::is_dpapi_sealed(text.trim()) => return None,
        Some(text) => text.to_owned(),
        None => crate::secure::open_tagged_at(profile, "pending_ini", value)?,
    };
    Some([file.name().into(), section.into(), key.into(), value])
}

/// What `Server::start_hold` says of whatever it names ahead of this.
pub(crate) const UNREAD: &str = " couldn't be read when the settings loaded";

/// What `Server::missing_secrets` calls the two passwords that have a setting of their own.
const ADMIN_PASSWORD: &str = "The admin password";
pub(crate) const JOIN_PASSWORD: &str = "The join password";

/// A saved server's secret that is sealed but couldn't be opened, which may only be for now. Saves write it back as it
/// was until it is replaced or given up.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct KeptSecret {
    /// The server's field it was in: a password, or `webhook_url`.
    field: &'static str,
    raw: serde_json::Value,
    /// The password of the game's own settings file, in use meanwhile. Changed, it is no longer waited for.
    stand_in: Option<String>,
}

impl KeptSecret {
    /// What the server isn't started without, when that is this.
    fn hold(&self) -> Option<&'static str> {
        match self.field {
            "rcon_password" if self.stand_in.is_none() => Some(ADMIN_PASSWORD),
            "server_password" if self.stand_in.is_none() => Some(JOIN_PASSWORD),
            _ => None,
        }
    }

    pub(crate) fn open(&self, endpoint: &str) -> Option<String> {
        let profile = Some(endpoint).filter(|endpoint| !endpoint.is_empty());
        if let Some(text) = self.raw.as_str() {
            return crate::secure::unseal_at(profile, self.field, text);
        }
        crate::secure::open_tagged_at(profile, self.field, &self.raw)
    }
}

/// What became of a kept secret that could be opened after all.
#[derive(Debug, PartialEq)]
pub(crate) enum Opened {
    /// The server had none without it.
    InUse(&'static str),
    /// The game's own is in use, and stays.
    Differs(&'static str),
}

/// An app secret as it was saved, where it couldn't be opened, beside the one in use.
type AppSecret<'a> = (&'static str, &'a mut String, &'a mut String);

fn is_sealed(value: &serde_json::Value) -> bool {
    sealed_text(value).is_some()
}

fn is_bare_linux_secret(value: &serde_json::Value) -> bool {
    value.as_str().is_some_and(crate::secure::is_linux_sealed)
}

fn sealed_text(value: &serde_json::Value) -> Option<&str> {
    use crate::secure::{is_dpapi_sealed, is_sealed, linux_tagged_text};

    match value {
        serde_json::Value::String(text) if is_sealed(text) || is_dpapi_sealed(text.trim()) => Some(text),
        serde_json::Value::Object(fields) if fields.len() == 1 => fields
            .get("dpapi_v1")
            .and_then(serde_json::Value::as_str)
            .filter(|text| is_dpapi_sealed(text))
            .or_else(|| linux_tagged_text(value)),
        _ => None,
    }
}

fn sealed_waiting_text(value: &serde_json::Value) -> Option<&str> {
    sealed_text(value)
        .or_else(|| crate::secure::dpapi_zip_tagged_text(value))
        .or_else(|| crate::secure::linux_zip_tagged_text(value))
}

fn waiting_change(key: &str) -> String {
    format!("The waiting change to {}", key.trim())
}

/// What couldn't be read when the settings loaded, in words.
#[derive(Default)]
struct Lost {
    servers: Vec<String>,
    app: Vec<String>,
    /// Passwords that were taken from the game's own settings file instead.
    refilled: Vec<String>,
    /// Passwords that can be read again, but aren't the ones taken from there.
    differs: Vec<String>,
    /// Waiting edits that are gone from the settings.
    dropped: Vec<String>,
    /// Some of it isn't written back by saves.
    damaged: bool,
}

impl Lost {
    fn differs_note(&self) -> String {
        if self.differs.is_empty() {
            return String::new();
        }
        format!(
            " Can be read again, but differs from the one in GameUserSettings.ini, which stays in use until you set it: {}.",
            self.differs.join(", ")
        )
    }
}

type LostEdits = Vec<(String, Option<String>)>;

/// The text of the game's own GameUserSettings.ini of the server at `index`, in the settings folders of them all. Empty
/// when it isn't that server's alone: a file several profiles write, by whatever path they reach it, holds whichever
/// started last's passwords.
fn own_game_text(folder: &str, index: usize, ini_dirs: &[PathBuf]) -> String {
    let file = ini_dirs[index].join(WaitingIni::User.name());
    let own = Path::new(folder).is_absolute()
        && !crate::paths::is_linked_file(&file).unwrap_or(true)
        && ini_dirs
            .iter()
            .enumerate()
            .all(|(other, dir)| other == index || !crate::paths::host::maybe_same_folder(dir, &ini_dirs[index]));
    if own {
        crate::ini::read_text(&file).unwrap_or_default()
    } else {
        String::new()
    }
}

/// A password in that text. One that is empty, in quotes or not, is none.
fn game_password(text: &str, key: &str) -> Option<String> {
    let held = crate::ini::get(text, "ServerSettings", key)?;
    let bare = held.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')).unwrap_or(&held);
    (!bare.trim_matches(|c: char| c == '"' || c.is_whitespace()).is_empty()).then(|| bare.to_string())
}

/// The two passwords with a setting of their own: the field, what a hold calls it and its key in the game's file.
const PASSWORDS: [(&str, &str, &str); 2] = [
    ("rcon_password", ADMIN_PASSWORD, "ServerAdminPassword"),
    ("server_password", JOIN_PASSWORD, "ServerPassword"),
];

/// The target of a well-formed Linux waiting row. Keep the whole row so its original fields survive a save or undo.
fn foreign_waiting_file(row: &serde_json::Value) -> Option<&str> {
    let (file, value, is_file_row) = match row.as_array()?.as_slice() {
        [file, value] => (file, value, true),
        [file, section, key, value] if section.is_string() && key.is_string() => (file, value, false),
        _ => return None,
    };
    let recognized = is_bare_linux_secret(value)
        || crate::secure::linux_tagged_text(value).is_some()
        || (is_file_row && crate::secure::linux_zip_tagged_text(value).is_some());
    let foreign_dpapi =
        cfg!(target_os = "linux") && (is_sealed(value) || (is_file_row && crate::secure::dpapi_zip_tagged_text(value).is_some()));
    if !(recognized || foreign_dpapi) {
        return None;
    }
    let file = file.as_str()?;
    WaitingIni::parse(file)?;
    Some(file)
}

fn waiting_password(key: &str) -> Option<String> {
    key.to_lowercase()
        .contains("password")
        .then(|| match ManagedPassword::for_ini(WaitingIni::User.name(), "ServerSettings", key) {
            Some(ManagedPassword::Admin) => ADMIN_PASSWORD.to_string(),
            Some(ManagedPassword::Join) => JOIN_PASSWORD.to_string(),
            None => waiting_change(key),
        })
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(from = "ForeignWaitingNote")]
pub(crate) struct ForeignWaiting {
    row: serde_json::Value,
    // The number of readable rows ahead of this row in its own queue.
    readable_before: usize,
    holds_start: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ForeignWaitingNote {
    Ordered {
        row: serde_json::Value,
        readable_before: usize,
        holds_start: bool,
    },
    Legacy(serde_json::Value),
}

impl From<ForeignWaitingNote> for ForeignWaiting {
    fn from(note: ForeignWaitingNote) -> Self {
        let (row, readable_before, holds_start) = match note {
            ForeignWaitingNote::Ordered {
                row,
                readable_before,
                holds_start,
            } => (row, readable_before, holds_start),
            // Old notes appended the opaque rows and did not record whether a password was available.
            ForeignWaitingNote::Legacy(row) => (row, usize::MAX, true),
        };
        Self {
            row,
            readable_before,
            holds_start,
        }
    }
}

impl ForeignWaiting {
    pub(crate) fn same_payload(&self, other: &Self) -> bool {
        self.row == other.row
    }

    fn is_entry(&self) -> bool {
        self.row.get(3).is_some()
    }

    fn file(&self) -> Option<&str> {
        foreign_waiting_file(&self.row)
    }

    fn key(&self) -> Option<&str> {
        self.row.get(2)?.as_str()
    }

    fn hold(&self) -> Option<String> {
        self.key().filter(|_| self.holds_start).and_then(waiting_password)
    }

    fn bound_position(&mut self, files: usize, ini: usize) {
        self.readable_before = self.readable_before.min(if self.is_entry() { ini } else { files });
    }

    fn move_after(&mut self, files: usize, ini: usize) {
        self.readable_before += if self.is_entry() { ini } else { files };
    }
}

/// Move an opaque row's position with its readable neighbours, including when a restore splits the queue for undo.
fn retain_waiting<const N: usize>(
    rows: &mut Vec<[String; N]>,
    foreign: &mut [ForeignWaiting],
    mut keep: impl FnMut(&[String; N]) -> bool,
    take_foreign: impl Fn(&ForeignWaiting) -> bool,
) {
    if !foreign.iter().any(|row| row.is_entry() == (N == 4)) {
        rows.retain(keep);
        return;
    }
    let mut kept_before = Vec::with_capacity(rows.len() + 1);
    let mut kept = 0;
    kept_before.push(kept);
    rows.retain(|row| {
        let keep = keep(row);
        kept += usize::from(keep);
        kept_before.push(kept);
        keep
    });
    for row in foreign.iter_mut().filter(|row| row.is_entry() == (N == 4)) {
        let at = row.readable_before.min(kept_before.len() - 1);
        let kept = kept_before[at];
        row.readable_before = if take_foreign(row) { at - kept } else { kept };
    }
}

/// The waiting edits that can be applied here, the Linux rows kept for transfer, and the unreadable edits.
// A lost whole file doesn't hold a server: a start writes the admin and join passwords over it anyway, and what else it
// held isn't known. A lost edit of another password, such as the spectator's, does while the game has none, as nothing
// found says what ASA does without one.
fn reopen_waiting(saved: &serde_json::Value, endpoint: &str, remaining: &mut u64) -> (QueuedEdits, LostEdits) {
    let profile = Some(endpoint).filter(|endpoint| !endpoint.is_empty());
    let text = |row: &serde_json::Value, at: usize| row.get(at).and_then(serde_json::Value::as_str).map(str::to_string);
    let mut edits = QueuedEdits::default();
    let mut lost = Vec::new();
    for (field, length) in [("pending_files", 2), ("pending_ini", 4)] {
        let Some(rows) = saved.get(field) else { continue };
        let Some(rows) = rows.as_array() else {
            lost.push(("every waiting edit".to_string(), None));
            continue;
        };
        for row in rows.iter().filter(|row| **row != hold_mark()) {
            let opened = if length == 2 {
                (*remaining > 0)
                    .then(|| opened_file(row, profile))
                    .flatten()
                    .filter(|file| take_draft_bytes(remaining, file))
                    .map(|row| edits.files.push(row))
            } else {
                opened_entry(row, profile).map(|row| edits.ini.push(row))
            };
            if opened.is_some() {
                continue;
            }
            if row.as_array().is_some_and(|row| row.len() == length) && foreign_waiting_file(row).is_some() {
                edits.foreign.push(ForeignWaiting {
                    row: row.clone(),
                    readable_before: if length == 2 { edits.files.len() } else { edits.ini.len() },
                    holds_start: false,
                });
                continue;
            }
            let file = text(row, 0).as_deref().and_then(WaitingIni::parse).map(WaitingIni::name);
            let key = text(row, 2).filter(|_| length == 4);
            lost.push((
                match (&key, file) {
                    (Some(key), Some(file)) => format!("{} in {file}", key.trim()),
                    (Some(key), None) => key.trim().to_string(),
                    (None, Some(file)) if length == 2 => format!("a whole {file}"),
                    _ => "a damaged waiting edit".to_string(),
                },
                key,
            ));
        }
    }
    (edits, lost)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
#[cfg_attr(target_os = "linux", serde(remote = "Self"))]
pub struct Server {
    pub name: String,
    pub folder: String,
    pub map: String,
    #[serde(deserialize_with = "game_port")]
    pub port: u16,
    #[serde(deserialize_with = "rcon_port")]
    pub rcon_port: u16,
    /// The game's -UDPSocketPort, for Steam networking. Left out of the start line when unset.
    pub udp_port: Option<u16>,
    pub rcon_enabled: bool,
    #[serde(with = "crate::secure::rcon_password")]
    pub rcon_password: String,
    pub max_players: u32,
    pub battleye: bool,
    pub multihome_ip: String,
    pub active_event: String,
    /// The manual event picker owns this mod; ordinary Mods entries are independent.
    pub manual_event_mod: Option<u64>,
    pub event_colour_chance: Option<f32>,
    pub auto_managed_mods: bool,
    pub mods: Vec<u64>,
    pub mod_names: BTreeMap<u64, String>,
    pub disabled_mods: Vec<u64>,
    /// Mods given to the game as passive: loaded for their data, with their features off.
    pub passive_mods: Vec<u64>,
    /// Clear out every downloaded mod folder before each start, so the game fetches clean copies.
    pub clean_mods_on_start: bool,
    /// Keep a running map up if the next launch would drop all previously active mods.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hold_empty_mods: bool,
    pub reset_mods_on_restart: bool,
    /// Counts down and restarts when CurseForge has a newer file for a mod the server runs. Off,
    /// the game fetches it at its next start (-automanagedmods).
    pub restart_on_mod_update: bool,
    pub platforms: Vec<String>,
    pub force_respawn_dinos: bool,
    /// Adds -ForceRespawnDinos to the first start after each scheduled restart only.
    pub respawn_after_restart: bool,
    /// Restarts with warnings when the server stays over this many GB. 0 is off.
    pub memory_restart_gb: u32,
    /// Sends chat notices as Advanced Messages notifications instead of ServerChat.
    pub advanced_messages: bool,
    pub no_wild_babies: bool,
    pub no_game_analytics: bool,
    pub no_hang_detection: bool,
    pub no_anti_speed_hack: bool,
    pub clamp_item_quality: bool,
    pub wipe_tinker_exploit: bool,
    pub wipe_tinker_exploit_no_dinos: bool,
    pub clear_item_traits: bool,
    pub exclusive_join: bool,
    pub cluster_id: String,
    pub cluster_dir: String,
    /// Resolved by the owning host. Never bake its default into exported profiles.
    #[serde(skip)]
    pub inherited_cluster_dir: String,
    #[serde(serialize_with = "crate::launch::saved_extra_args")]
    pub extra_args: String,
    pub use_server_api: bool,
    /// Local administrator consent for one direct launch after a confirmed cache stall.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub api_cache_fallback: bool,
    pub auto_start: bool,
    pub auto_update: bool,
    /// Explicit approval to use an adopted Steam branch for automatic updates in this folder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steam_auto_branch: Option<(String, String)>,
    /// Minutes between looks for a new game build while auto update is on. Zero checks every 10 minutes.
    pub update_check_minutes: u32,
    /// Minutes of warning before an automatic update restarts a running server. None uses the restart countdown.
    pub update_warn_minutes: Option<u32>,
    /// Minutes a start may take before the server counts as stuck and is restarted once. Zero leaves it off.
    pub startup_timeout_minutes: u32,
    /// The manifest this server was rolled back to, empty when it runs the latest version.
    pub rollback_manifest: String,
    pub skip_multi: bool,
    pub restart_enabled: bool,
    pub restart_time: String,
    pub restarts_per_day: u32,
    pub auto_times: bool,
    pub manual_times: Vec<String>,
    pub restart_days: u8,
    pub restart_update: bool,
    /// Minutes before a scheduled restart to warn players, typed by the user. Empty keeps the standard steps.
    pub warning_times: String,
    /// Restarts a running server this many hours after it started, again and again (1 to 24). Zero is off.
    pub restart_every_hours: u32,
    /// Sends DestroyWildDinos to the running server every `dino_wipe_minutes`.
    pub dino_wipe: bool,
    pub dino_wipe_minutes: u32,
    pub omit_start: bool,
    pub countdown_command: String,
    pub shutdown_command: String,
    pub backup_minutes: u32,
    pub max_backups: u32,
    /// Zips Game.ini and GameUserSettings.ini on their own timer, running or not.
    pub settings_backup: bool,
    pub settings_backup_minutes: u32,
    pub settings_backup_keep: u32,
    /// Zips a player's profile when they join or leave, keeping `player_backup_keep` zips for each player.
    pub player_backup: bool,
    pub player_backup_keep: u32,
    pub advanced_backups: bool,
    pub include_profiles: bool,
    pub include_cluster: bool,
    pub tiered_backups: bool,
    pub keep_all_hours: i64,
    pub per_day_days: i64,
    pub per_day: u32,
    pub daily_days: i64,
    #[serde(with = "crate::secure::webhook_url")]
    pub webhook_url: String,
    pub alerts: Vec<AlertRule>,
    pub session_name: String,
    #[serde(with = "crate::secure::server_password")]
    pub server_password: String,
    pub motd: String,
    pub motd_seconds: u32,
    pub firewall_rule: bool,
    pub console_timestamps: bool,
    pub broadcast_mod: bool,
    pub cpu_mask: u64,
    /// CPUs past the first group of 64, which a mask can't hold.
    pub cpu_extra: Vec<u32>,
    pub priority: u8,
    pub messages: Vec<Message>,
    /// This server's name in the addresses given to the game, which stays put when the list changes.
    pub endpoint: String,
    /// What AI assistants and scripts may do with this server, as a position in `TOOL_ACCESS`.
    pub tool_access: u8,
    pub dynamic_enabled: bool,
    pub dynamic_base: String,
    pub dynamic_tuning: String,
    pub dynamic_profiles: Vec<DynamicProfile>,
    /// Stops timed profiles switching on. Events and overrides still apply.
    pub dynamic_paused: bool,
    /// Legacy name of the override profile.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub dynamic_override: String,
    /// A profile that beats everything else until the time below, in seconds since 1970.
    pub dynamic_override_id: String,
    pub dynamic_override_until: Option<i64>,
    pub schedule_events: bool,
    pub events: Vec<EventRule>,
    pub wipe_day: u8,
    pub wipe_weeks: bool,
    pub wipe_frequency: u32,
    pub next_wipe: Option<String>,
    pub manage_admins: bool,
    /// This app's own admin link is in the server's settings, so any other link there was put in by hand.
    pub admin_link_written: bool,
    /// The exact admin list address this app last wrote into the server's settings, which is the only one it removes or
    /// replaces. It stays after management is turned off, until the next start takes the address out.
    pub admin_list_written: String,
    pub admins: Vec<String>,
    pub history: Arc<Vec<HistoryEntry>>,
    /// The game version read from the server program, and that program's date when it was read.
    pub ark_version: String,
    pub ark_version_stamp: u64,
    pub tab_order: i32,
    pub custom_map: bool,
    pub map_mod: Option<u64>,
    /// Custom maps the user saved to pick from again: the map's name and, if it has one, its mod.
    pub saved_maps: Vec<SavedMap>,
    pub hide_from_status: bool,
    pub backup_dir: String,
    pub auto_update_api: bool,
    pub api_version: String,
    pub dev_mods: Vec<u64>,
    pub pause_messages: bool,
    pub alert_folder_name: bool,
    pub alert_ten_seconds: bool,
    pub admin_tags: String,
    pub broadcast_mod_id: u64,
    pub broadcast_command: String,
    /// Whole ini files saved while the server ran, written again at its next start.
    #[serde(serialize_with = "sealed_files", deserialize_with = "opened_files")]
    pub pending_files: Vec<[String; 2]>,
    /// Sealed preimage and generation for checked whole-file edits. Never portable.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) ini_guards: BTreeMap<String, String>,
    /// Edits made while running: file, section, key, value. Applied again at the next start.
    #[serde(serialize_with = "sealed_entries", deserialize_with = "opened_entries")]
    pub pending_ini: Vec<[String; 4]>,
    /// Opaque waiting rows kept with the queue but never sent to the game.
    #[serde(skip)]
    pub(crate) foreign_pending: Vec<ForeignWaiting>,
    /// Keeps Game.ini and GameUserSettings.ini read-only while the server runs, so it can't rewrite them.
    pub lock_ini: bool,
    /// Passwords, and waiting edits holding one, that couldn't be read when the settings loaded, in words. The server
    /// isn't started without them (`start_hold`). Saved, so the hold outlasts this run.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_secrets: Vec<String>,
    /// Labels added only by opaque rows. The rows re-establish these holds when they are still unreadable.
    #[cfg(target_os = "linux")]
    #[serde(skip)]
    pub(crate) queued_only_holds: std::collections::BTreeSet<String>,
    /// Those that are only sealed, found again at each load while they can't be opened.
    #[serde(skip)]
    pub(crate) kept: Vec<KeptSecret>,
    /// The passwords in `kept` the game's own stands in for, so one that can be opened later isn't switched to silently.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) from_ini: Vec<String>,
}

pub const STOP_START: &str = "This server will stop in";

/// The wording of the countdown players see.
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct StopTexts {
    pub start: String,
    pub minutes: String,
    pub seconds: String,
    pub end: String,
}

impl Default for StopTexts {
    fn default() -> Self {
        Self {
            start: STOP_START.into(),
            minutes: "minutes".into(),
            seconds: "seconds".into(),
            end: "Log out now to protect your progress".into(),
        }
    }
}

/// A message sent to players on a repeating timer.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Message {
    pub text: String,
    pub minutes: u32,
    pub days: u8,
    pub broadcast: bool,
    pub send_immediately: bool,
    pub fixed_time: bool,
    pub time: String,
    /// Only for telling messages apart in the list.
    pub name: String,
    pub paused: bool,
    /// Sends the text to the console as a command, not to players.
    pub rcon: bool,
}

impl Default for Message {
    fn default() -> Self {
        Self {
            text: String::new(),
            minutes: 60,
            days: ALL_DAYS,
            broadcast: false,
            send_immediately: false,
            fixed_time: false,
            name: String::new(),
            paused: false,
            rcon: false,
            time: "12:00".into(),
        }
    }
}

/// Settings that apply live during a time window, for example weekend rates.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DynamicProfile {
    pub id: String,
    pub name: String,
    pub ini: String,
    /// Live tuning sent only while this profile is in force. Empty means the server's own.
    pub tuning: String,
    /// The shared profile this follows, if any. `ini` and `tuning` then hold copies of its text.
    pub shared: String,
    /// The rates it had before being linked to a shared profile, to go back to.
    pub own_rates: Option<(String, String)>,
    pub days: u8,
    pub from: String,
    pub to: String,
    pub start_date: String,
    pub end_date: String,
    /// Day of the month this runs on, or 0 for any day.
    pub month_day: u32,
    /// A position in `PROFILE_KINDS`: a daily window, a period over joined days, or one time.
    pub kind: u8,
    /// A joined period picks days of the month, not days of the week.
    pub monthly: bool,
    pub month_days: Vec<u32>,
    pub paused: bool,
    /// Removes a one time profile once it has finished.
    pub delete_when_done: bool,
}

impl Default for DynamicProfile {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: "Weekend event".into(),
            ini: "XPMultiplier=x2".into(),
            tuning: String::new(),
            shared: String::new(),
            own_rates: None,
            days: 96,
            from: "00:00".into(),
            to: "23:59".into(),
            start_date: String::new(),
            end_date: String::new(),
            month_day: 0,
            kind: 0,
            monthly: false,
            month_days: vec![1],
            paused: false,
            delete_when_done: false,
        }
    }
}

/// Rates kept once and followed by timed profiles on any server.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SharedProfile {
    pub id: String,
    pub name: String,
    pub ini: String,
    pub tuning: String,
}

/// A server's world as its owner last chose it: when, and its size then, 0 once wiped.
#[derive(Clone, Copy, Default, Serialize, Deserialize, PartialEq, Debug)]
#[serde(default)]
pub struct WorldMark {
    /// Seconds since 1970.
    pub at: i64,
    pub size: u64,
}

/// The size of a world as its server started, 0 when it was missing, kept while it may be a loss: the game fills an empty
/// map again before the first backup shows anything.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Debug)]
#[serde(default)]
pub struct SeenWorld {
    /// Seconds since 1970.
    pub at: i64,
    pub size: u64,
    /// The size before it, or 0 while it hasn't been compared with the backups.
    pub was: u64,
    /// The name of the newest backup from before it. Its place among them mustn't depend on the PC's clock.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub after: String,
    /// This app had cleared the wild dinos within a day before, which makes a save smaller for a while.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub dinos: bool,
}

/// The run that passed one-time switches, kept on disk so they are switched off exactly once, whenever
/// this app is closed or crashes.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Debug)]
#[serde(default)]
pub struct OneShotRun {
    /// The game's process, and when Windows created it. 0 from just before the launch until it is known.
    pub pid: u32,
    pub created: u64,
    pub flags: Vec<String>,
    /// Already switched off, so one that's on was ticked since.
    pub cleared: bool,
}

/// A game build the first installation of Update all didn't come up on, kept on disk so the others stay off it after this
/// app closed or crashed.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Debug)]
#[serde(default)]
pub struct HeldBuild {
    /// The id of the server that didn't come up.
    pub first: String,
    /// Empty when its Steam record couldn't be read.
    pub build: String,
    /// When it was given up on, in seconds since 1970.
    pub at: i64,
}

/// Why a stopped server is down, kept on disk so it can be told after this app closed or crashed.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Debug)]
#[serde(default)]
pub struct DownMark {
    /// When it ended or its stop began, in milliseconds since 1970.
    pub at: i64,
    /// This app stopped it and was going to start it again. Otherwise it went down by itself.
    pub planned: bool,
    /// The plan was an update.
    pub update: bool,
    /// Discord was told of the plan that never finished.
    pub told: bool,
    /// It closed before it was up.
    pub early: bool,
    /// How many seconds it had run.
    pub ran: u64,
    /// ArkAPI had no files for the installed build.
    pub no_api_build: bool,
    /// Its log ended with the game saying the world save is damaged.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub world_damaged: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log: Option<crate::checks::RunLog>,
}

/// Someone who has played on the server.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HistoryEntry {
    pub name: String,
    /// The in-game name, once the player has said something in chat.
    pub profile: String,
    pub id: String,
    pub first_seen: String,
    pub last_seen: String,
    pub sessions: u32,
}

pub const TOOL_ACCESS: [&str; 3] = ["Hidden", "Watch only", "Control"];
pub const WATCH_ONLY: u8 = 1;
pub const CONTROL: u8 = (TOOL_ACCESS.len() - 1) as u8;

fn control() -> u8 {
    CONTROL
}

impl Default for Server {
    fn default() -> Self {
        Self {
            name: "New server".into(),
            folder: String::new(),
            map: "TheIsland_WP".into(),
            port: 7777,
            rcon_port: 27020,
            udp_port: None,
            rcon_enabled: true,
            rcon_password: String::new(),
            max_players: 32,
            battleye: false,
            multihome_ip: String::new(),
            active_event: String::new(),
            manual_event_mod: None,
            event_colour_chance: None,
            auto_managed_mods: true,
            mods: Vec::new(),
            mod_names: BTreeMap::new(),
            disabled_mods: Vec::new(),
            passive_mods: Vec::new(),
            clean_mods_on_start: false,
            hold_empty_mods: false,
            reset_mods_on_restart: false,
            restart_on_mod_update: false,
            platforms: vec!["PC".into()],
            force_respawn_dinos: false,
            respawn_after_restart: false,
            memory_restart_gb: 0,
            advanced_messages: false,
            no_wild_babies: false,
            no_game_analytics: true,
            no_hang_detection: false,
            no_anti_speed_hack: false,
            clamp_item_quality: false,
            wipe_tinker_exploit: false,
            wipe_tinker_exploit_no_dinos: false,
            clear_item_traits: false,
            exclusive_join: false,
            cluster_id: String::new(),
            cluster_dir: String::new(),
            inherited_cluster_dir: String::new(),
            extra_args: String::new(),
            use_server_api: false,
            api_cache_fallback: false,
            auto_start: false,
            auto_update: false,
            steam_auto_branch: None,
            update_check_minutes: 0,
            update_warn_minutes: None,
            startup_timeout_minutes: 0,
            rollback_manifest: String::new(),
            skip_multi: false,
            restart_enabled: false,
            restart_time: "04:00".into(),
            restarts_per_day: 1,
            auto_times: true,
            manual_times: Vec::new(),
            restart_days: ALL_DAYS,
            restart_update: true,
            warning_times: String::new(),
            restart_every_hours: 0,
            dino_wipe: false,
            dino_wipe_minutes: 60,
            omit_start: false,
            countdown_command: String::new(),
            shutdown_command: String::new(),
            backup_minutes: 15,
            max_backups: 100,
            settings_backup: false,
            settings_backup_minutes: 60,
            settings_backup_keep: 10,
            player_backup: false,
            player_backup_keep: crate::backup::PLAYER_KEEP_DEFAULT,
            advanced_backups: true,
            include_profiles: true,
            include_cluster: false,
            tiered_backups: false,
            keep_all_hours: 4,
            per_day_days: 3,
            per_day: 4,
            daily_days: 7,
            webhook_url: String::new(),
            alerts: crate::webhooks::default_rules(),
            session_name: "My ARK Server".into(),
            server_password: String::new(),
            motd: String::new(),
            motd_seconds: 30,
            firewall_rule: true,
            console_timestamps: true,
            broadcast_mod: false,
            cpu_mask: 0,
            cpu_extra: Vec::new(),
            priority: 0,
            messages: Vec::new(),
            endpoint: String::new(),
            tool_access: 0,
            dynamic_enabled: false,
            dynamic_base: String::new(),
            dynamic_tuning: String::new(),
            dynamic_profiles: Vec::new(),
            dynamic_paused: false,
            dynamic_override: String::new(),
            dynamic_override_id: String::new(),
            dynamic_override_until: None,
            schedule_events: false,
            events: events::defaults(),
            wipe_day: 0,
            wipe_weeks: false,
            wipe_frequency: 1,
            next_wipe: None,
            manage_admins: false,
            admin_link_written: false,
            admin_list_written: String::new(),
            admins: Vec::new(),
            history: Arc::default(),
            ark_version: String::new(),
            ark_version_stamp: 0,
            tab_order: 0,
            custom_map: false,
            map_mod: None,
            saved_maps: Vec::new(),
            hide_from_status: false,
            backup_dir: String::new(),
            auto_update_api: false,
            api_version: String::new(),
            dev_mods: Vec::new(),
            pause_messages: false,
            alert_folder_name: false,
            alert_ten_seconds: false,
            admin_tags: String::new(),
            broadcast_mod_id: crate::launch::BROADCAST_MOD_ID,
            broadcast_command: crate::launch::BROADCAST_MOD_COMMAND.to_string(),
            pending_files: Vec::new(),
            ini_guards: BTreeMap::new(),
            pending_ini: Vec::new(),
            foreign_pending: Vec::new(),
            lock_ini: true,
            missing_secrets: Vec::new(),
            #[cfg(target_os = "linux")]
            queued_only_holds: Default::default(),
            kept: Vec::new(),
            from_ini: Vec::new(),
        }
    }
}

/// A custom map kept in a list. The launch line still comes from `Server::map` and `map_mod`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedMap {
    pub name: String,
    pub mod_id: Option<u64>,
}

/// The most maps a server keeps in its list.
pub const MAX_SAVED_MAPS: usize = 50;

/// True for a name that is one folder below its parent. Windows drops trailing dots and spaces, so
/// `.`, `..` and `...` all mean the parent itself, and a colon would name a drive or a hidden stream.
pub(crate) fn single_folder(name: &str) -> bool {
    !name.trim_end_matches(['.', ' ']).is_empty()
        && !name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
        && !name.chars().any(char::is_control)
}

/// Settings edits waiting for a server's next start, set aside by a restore so its Undo can bring them back.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct QueuedEdits {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) ini_guards: BTreeMap<String, String>,
    #[serde(serialize_with = "note_entries", deserialize_with = "opened_note_entries")]
    pub ini: Vec<[String; 4]>,
    pub files: Vec<[String; 2]>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) foreign: Vec<ForeignWaiting>,
    /// The undo archive this note goes with (`Targets::undo_identity`), empty for a note beside a settings backup.
    #[serde(default)]
    pub archive: String,
    /// Settings ZIPs can represent one physical file shared by several profiles.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub profiles: BTreeMap<String, QueuedEdits>,
}

// The entire note is protected separately, so retain its existing tuple and value format.
fn note_entries<S: serde::Serializer>(entries: &[[String; 4]], to: S) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeSeq;
    let mut list = to.serialize_seq(Some(entries.len()))?;
    for [file, section, key, value] in entries {
        let (section, key) = credential_location(file, section, key);
        list.serialize_element(&[file.as_str(), section, key, value.as_str()])?;
    }
    list.end()
}

fn opened_note_entries<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Vec<[String; 4]>, D::Error> {
    let mut entries = Vec::<[String; 4]>::deserialize(from)?;
    for [file, section, key, _] in &mut entries {
        if let Some(password) = ManagedPassword::for_ini(file, section, key) {
            *section = "ServerSettings".into();
            *key = password.canonical_key().into();
        }
    }
    Ok(entries)
}

impl QueuedEdits {
    /// As `load`, for a note that goes with an undo archive: one made for another archive, or none, is ignored.
    pub fn load_for(path: &Path, archive: &str) -> io::Result<Self> {
        let note = Self::load(path)?;
        Ok(if note.archive == archive { note } else { Self::default() })
    }

    pub fn is_empty(&self) -> bool {
        self.ini.is_empty() && self.files.is_empty() && self.foreign.is_empty() && self.profiles.is_empty()
    }

    /// Adds `more` after what is held.
    pub fn extend(&mut self, mut more: QueuedEdits) {
        // The undo archive a note goes with stays what it was.
        for row in &mut self.foreign {
            row.bound_position(self.files.len(), self.ini.len());
        }
        for row in &mut more.foreign {
            row.bound_position(more.files.len(), more.ini.len());
            row.move_after(self.files.len(), self.ini.len());
        }
        self.ini.extend(more.ini);
        for row in &more.files {
            self.ini_guards.remove(&row[0]);
        }
        self.ini_guards.extend(more.ini_guards);
        self.files.extend(more.files);
        self.foreign.extend(more.foreign);
        for (endpoint, edits) in more.profiles {
            self.profiles.entry(endpoint).or_default().extend(edits);
        }
    }

    /// The files a waiting edit may name, as the settings page and the bot queue them. Anything else would be
    /// written to a path the note chose.
    fn names_only_settings_files(&self) -> bool {
        let ok = |file: &str| WaitingIni::parse(file).is_some();
        self.ini.iter().all(|p| ok(&p[0]))
            && self.files.iter().all(|p| ok(&p[0]))
            && self.ini_guards.keys().all(|name| self.files.iter().any(|row| &row[0] == name))
            && self.foreign.iter().all(|row| row.file().is_some())
            && self
                .profiles
                .values()
                .all(|edits| edits.profiles.is_empty() && edits.names_only_settings_files())
    }

    /// What was kept in `path`: nothing when there is no note. An Err when there is one that can't be decrypted,
    /// parsed or trusted, which the caller must not take for an empty note, as the note is then all that holds the edits.
    pub fn load(path: &Path) -> io::Result<Self> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        let text = text.trim();
        // Notes first written by an earlier version were plain JSON.
        let json = if text.starts_with('{') {
            text.to_string()
        } else {
            crate::secure::unseal_at(Some("host"), "note", text).ok_or_else(|| {
                io::Error::other("the note can't be decrypted, perhaps because it was saved on another system or by another user")
            })?
        };
        let edits: Self = serde_json::from_str(&json).map_err(|error| io::Error::other(format!("the note can't be read: {error}")))?;
        if !edits.names_only_settings_files() {
            return Err(io::Error::other("the note names a file that isn't a settings file"));
        }
        Ok(edits)
    }

    /// Undo notes can hold queues for several profiles, so the note is sealed for this host.
    pub fn store(&self, path: &Path) -> io::Result<()> {
        Self::protect_foreign_note(path)?;
        if self.is_empty() {
            return match fs::remove_file(path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            };
        }
        let json = serde_json::to_string(self).map_err(io::Error::other)?;
        let sealed =
            crate::secure::seal_at(Some("host"), "note", &json).ok_or_else(|| io::Error::other("the note couldn't be encrypted"))?;
        atomic_write(path, sealed.as_bytes())
    }

    /// A foreign note may be the only copy of those edits. Report it before replacing or deleting it.
    pub(crate) fn protect_foreign_note(path: &Path) -> io::Result<()> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::InvalidData) => return Ok(()),
            Err(error) => return Err(io::Error::other(format!("the earlier undo note couldn't be read: {error}"))),
        };
        let text = text.trim();
        #[cfg(not(target_os = "linux"))]
        if crate::secure::is_linux_sealed(text) {
            return Err(io::Error::other(format!(
                "the undo note at {} was saved on another system and was kept",
                path.display()
            )));
        }
        #[cfg(target_os = "linux")]
        if crate::secure::is_sealed(text) && crate::secure::unseal_at(Some("host"), "note", text).is_none() {
            return Err(io::Error::other(format!(
                "the undo note at {} couldn't be decrypted and was kept",
                path.display()
            )));
        }
        Ok(())
    }
}

impl Server {
    pub(crate) fn has_kept_secret(&self, field: &str) -> bool {
        self.kept.iter().any(|kept| kept.field == field)
    }

    pub(crate) fn clear_kept_secret(&mut self, field: &str) -> bool {
        let before = self.kept.len();
        self.kept.retain(|kept| kept.field != field);
        self.kept.len() != before
    }

    /// Adds the current custom map to the saved list, or updates its mod if the name is there already.
    /// Returns true when it is new.
    pub fn save_map(&mut self) -> Result<bool, &'static str> {
        if !self.safe_map_name() {
            return Err("Type the map's name first. It can't hold spaces, slashes, quotes, ? or dots in a row.");
        }
        let name = self.map.trim().to_string();
        let mod_id = self.map_mod;
        if let Some(found) = self.saved_maps.iter_mut().find(|m| m.name.eq_ignore_ascii_case(&name)) {
            found.mod_id = mod_id;
            return Ok(false);
        }
        if self.saved_maps.len() >= MAX_SAVED_MAPS {
            return Err("The list is full. Remove a map you no longer use first.");
        }
        self.saved_maps.push(SavedMap { name, mod_id });
        Ok(true)
    }

    /// Makes a saved map the server's custom map. The launch line is built from it as before.
    pub fn pick_map(&mut self, position: usize) -> bool {
        let Some(saved) = self.saved_maps.get(position).cloned() else {
            return false;
        };
        let name = saved.name.trim();
        if name.is_empty() || name.contains(['/', '\\']) || name.contains("..") {
            return false;
        }
        self.custom_map = true;
        self.map = name.to_string();
        self.map_mod = saved.mod_id;
        true
    }

    /// Takes a map off the saved list. The map in use stays as it is.
    pub fn forget_map(&mut self, position: usize) -> bool {
        (position < self.saved_maps.len())
            .then(|| self.saved_maps.remove(position))
            .is_some()
    }

    pub(crate) fn game_dir(&self) -> PathBuf {
        PathBuf::from(&self.folder).join("ShooterGame")
    }

    pub fn win64(&self) -> PathBuf {
        self.game_dir().join("Binaries").join("Win64")
    }

    pub fn server_exe(&self) -> PathBuf {
        self.win64().join("ArkAscendedServer.exe")
    }

    pub fn program(&self) -> PathBuf {
        if self.use_server_api {
            self.win64().join("AsaApiLoader.exe")
        } else {
            self.server_exe()
        }
    }

    pub fn installed(&self) -> bool {
        !self.folder.is_empty() && self.server_exe().is_file()
    }

    pub fn ini_dir(&self) -> PathBuf {
        self.game_dir().join("Saved").join("Config").join("WindowsServer")
    }

    pub fn cluster_follows_install(&self) -> bool {
        self.cluster_dir.trim().is_empty() && self.inherited_cluster_dir.trim().is_empty()
    }

    /// Explicit per-server folder, host default, then the legacy install parent.
    pub fn cluster_folder(&self) -> String {
        if !self.cluster_dir.trim().is_empty() {
            return self.cluster_dir.clone();
        }
        if !self.inherited_cluster_dir.trim().is_empty() {
            return self.inherited_cluster_dir.clone();
        }
        let parent = std::path::Path::new(&self.folder).parent();
        parent.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()
    }

    pub fn ban_list(&self) -> PathBuf {
        self.win64().join("BanList.txt")
    }

    pub fn join_list(&self) -> PathBuf {
        self.win64().join("PlayersJoinNoCheckList.txt")
    }

    /// How this server is named in the addresses given to the game.
    pub fn local_name(&self, index: usize) -> String {
        if self.endpoint.is_empty() {
            index.to_string()
        } else {
            self.endpoint.clone()
        }
    }

    /// Takes every mod off the list, with all that is kept about each.
    pub(crate) fn clear_mods(&mut self) {
        self.mods.clear();
        self.mod_names.clear();
        self.disabled_mods.clear();
        self.passive_mods.clear();
        self.dev_mods.clear();
    }

    /// Takes a mod off the list, along with how it was marked.
    pub(crate) fn remove_mod(&mut self, id: u64) {
        self.mods.retain(|m| *m != id);
        self.disabled_mods.retain(|m| *m != id);
        self.passive_mods.retain(|m| *m != id);
        self.dev_mods.retain(|m| *m != id);
    }

    pub(crate) fn add_mod(&mut self, id: u64) {
        if !self.mods.contains(&id) {
            self.mods.push(id);
        }
    }

    /// Sets a flag list's entry for `id`, only while `mods` still has it: a click on a row that a tool has removed meanwhile writes nothing.
    pub(crate) fn set_mod_flag(mods: &[u64], list: &mut Vec<u64>, id: u64, enabled: bool) {
        list.retain(|m| *m != id);
        if enabled && mods.contains(&id) {
            list.push(id);
        }
    }

    /// Whether the server is limited to some CPUs. None chosen means all of them.
    pub fn cpus_limited(&self) -> bool {
        self.cpu_mask != 0 || !self.cpu_extra.is_empty()
    }

    /// Resolves old names before any rename, removal, or copy can change what they select.
    pub(crate) fn fix_live_settings(&mut self) -> bool {
        let mut changed = false;
        let mut seen = std::collections::HashSet::new();
        for profile in &mut self.dynamic_profiles {
            if profile.id.is_empty() || !seen.insert(profile.id.clone()) {
                loop {
                    profile.id = new_id();
                    if seen.insert(profile.id.clone()) {
                        break;
                    }
                }
                changed = true;
            }
        }
        if !self.dynamic_override.is_empty() || (self.dynamic_override_id.is_empty() && self.dynamic_override_until.is_some()) {
            if self.dynamic_override_id.is_empty() {
                // Unlike an event, the old override selected the first match even with an empty name,
                // and did not try another match if that profile expired.
                self.dynamic_override_id = self
                    .dynamic_profiles
                    .iter()
                    .find(|p| p.name == self.dynamic_override)
                    .map(|p| p.id.clone())
                    .unwrap_or_default();
                if self.dynamic_override_id.is_empty() {
                    self.dynamic_override_until = None;
                }
            }
            self.dynamic_override.clear();
            changed = true;
        }
        for event in &mut self.events {
            if let Some(id) = event.mod_id() {
                let normalized = id.to_string();
                if event.code != normalized {
                    event.code = normalized;
                    changed = true;
                }
            }
            if !event.profile.is_empty() {
                if event.profile_ids.is_empty() {
                    // Old events looked for the first matching name that had not finished. Preserve
                    // that order, including duplicate names that could be selected at different times.
                    event.profile_ids = self
                        .dynamic_profiles
                        .iter()
                        .filter(|p| p.name == event.profile)
                        .map(|p| p.id.clone())
                        .collect();
                }
                event.profile.clear();
                changed = true;
            }
        }
        // Older versions could put a padded numeric event in the flag instead of recognizing its mod.
        // Entries in the ordinary mod list have no provenance; never silently move or remove them.
        if let Ok(id) = self.active_event.trim().parse::<u64>() {
            if self.events.iter().any(|event| event.mod_id() == Some(id)) {
                self.manual_event_mod.get_or_insert(id);
                self.active_event.clear();
                changed = true;
            }
        }
        changed
    }

    /// Takes the passwords an older version queued from its settings rows, which a start no longer writes:
    /// the profile's own is. Only while the profile still has the one in `written`, the game's own settings
    /// file, as the last start wrote that: a profile that differs was set since. One that couldn't be
    /// opened waits for that, and an empty one is let go, as it could open the server to everyone.
    /// Returns whether anything changed, and which were left out.
    pub(crate) fn take_queued_passwords(&mut self, written: &str) -> (bool, Vec<&'static str>) {
        let bare = |text: &str| text.trim().trim_matches('"').trim().to_string();
        let (mut changed, mut left_out) = (false, Vec::new());
        for (password, (field, what, key)) in [ManagedPassword::Admin, ManagedPassword::Join].into_iter().zip(PASSWORDS) {
            let ours = |entry: &[String; 4]| {
                ManagedPassword::for_ini(&entry[0], &entry[1], &entry[2])
                    .is_some_and(|other| other.canonical_key() == password.canonical_key())
            };
            let Some(queued) = self.pending_ini.iter().rfind(|entry| ours(entry)).map(|entry| bare(&entry[3])) else {
                continue;
            };
            if self.kept.iter().any(|kept| kept.field == field) || self.missing_secrets.iter().any(|missing| missing == what) {
                continue;
            }
            let unchanged = crate::ini::get(written, "ServerSettings", key).is_some_and(|value| bare(&value) == bare(self.secret(field)));
            self.retain_pending_ini(|entry| !ours(entry));
            changed = true;
            if unchanged && !queued.is_empty() {
                password.set(self, queued);
            } else if queued != bare(self.secret(field)) {
                left_out.push(what);
            }
        }
        (changed, left_out)
    }

    /// Stops only the references to the identity that's going away.
    pub fn forget_profile(&mut self, id: &str) {
        if self.dynamic_override_id == id {
            self.dynamic_override_id.clear();
            self.dynamic_override_until = None;
        }
        for event in &mut self.events {
            event.profile_ids.retain(|linked| linked != id);
        }
    }

    /// Recheck a supervisor snapshot after reading files outside the config lock.
    pub(crate) fn same_dynamic_inputs(&self, other: &Self) -> bool {
        self.endpoint == other.endpoint
            && self.folder == other.folder
            && self.dynamic_enabled == other.dynamic_enabled
            && self.dynamic_base == other.dynamic_base
            && self.dynamic_tuning == other.dynamic_tuning
            && self.dynamic_profiles == other.dynamic_profiles
            && self.dynamic_paused == other.dynamic_paused
            && self.dynamic_override == other.dynamic_override
            && self.dynamic_override_id == other.dynamic_override_id
            && self.dynamic_override_until == other.dynamic_override_until
            && self.schedule_events == other.schedule_events
            && self.events == other.events
    }

    /// Takes a whole file just saved. Whatever waited for it is older and would undo it at the next start, and a
    /// server that isn't stopped rewrites its files on exit, so then it waits itself. Returns whether the queue changed.
    #[cfg(test)]
    pub fn queue_file(&mut self, file: &str, text: String, running: bool) -> bool {
        let waiting = self.pending_ini.len() + self.pending_files.len();
        self.retain_pending_ini(|p| p[0] != file);
        self.retain_pending_files(|p| p[0] != file);
        if running {
            self.pending_files.push([file.to_string(), text]);
        }
        running || waiting != self.pending_ini.len() + self.pending_files.len()
    }

    pub(crate) fn retain_pending_ini(&mut self, keep: impl FnMut(&[String; 4]) -> bool) {
        retain_waiting(&mut self.pending_ini, &mut self.foreign_pending, keep, |_| false);
    }

    pub(crate) fn retain_pending_files(&mut self, keep: impl FnMut(&[String; 2]) -> bool) {
        retain_waiting(&mut self.pending_files, &mut self.foreign_pending, keep, |_| false);
        self.ini_guards
            .retain(|name, _| self.pending_files.iter().any(|row| &row[0] == name));
    }

    pub(crate) fn acknowledge_files(&mut self, applied: &Self) {
        let newer: Vec<_> = self
            .ini_guards
            .keys()
            .chain(applied.ini_guards.keys())
            .filter(|name| self.ini_guards.get(*name) != applied.ini_guards.get(*name))
            .cloned()
            .collect();
        self.retain_pending_files(|row| newer.contains(&row[0]) || !applied.pending_files.contains(row));
    }

    /// Takes out what waits for the next start in these settings files, to be put back with `put_queued_back`.
    pub fn take_queued(&mut self, files: &[&str]) -> QueuedEdits {
        let mut taken = QueuedEdits::default();
        for &file in files {
            if let Some(guard) = self.ini_guards.remove(file) {
                taken.ini_guards.insert(file.into(), guard);
            }
        }
        let waits = |row: &ForeignWaiting| row.file().is_some_and(|file| files.contains(&file));
        retain_waiting(
            &mut self.pending_ini,
            &mut self.foreign_pending,
            |row| {
                if files.contains(&row[0].as_str()) {
                    taken.ini.push(row.clone());
                    return false;
                }
                true
            },
            waits,
        );
        retain_waiting(
            &mut self.pending_files,
            &mut self.foreign_pending,
            |row| {
                if files.contains(&row[0].as_str()) {
                    taken.files.push(row.clone());
                    return false;
                }
                true
            },
            waits,
        );
        let (foreign, kept) = std::mem::take(&mut self.foreign_pending).into_iter().partition(waits);
        self.foreign_pending = kept;
        taken.foreign = foreign;
        taken
    }

    /// Puts back edits set aside by `take_queued`, in front of whatever has waited since. A whole file that
    /// has a newer one waiting is left out, as the newer one would be written over it anyway.
    /// Returns whether the queue changed.
    pub fn put_queued_back(&mut self, mut saved: QueuedEdits) -> bool {
        // A start writes the waiting files first and then the single edits over them, so an older single edit would
        // land on top of a newer whole file. Those are dropped with the older whole files.
        let newer = |file: &str| {
            self.pending_files.iter().any(|now| now[0] == file)
                || self.foreign_pending.iter().any(|now| !now.is_entry() && now.file() == Some(file))
        };
        retain_waiting(&mut saved.ini, &mut saved.foreign, |old| !newer(&old[0]), |_| false);
        retain_waiting(&mut saved.files, &mut saved.foreign, |old| !newer(&old[0]), |_| false);
        saved.foreign.retain(|old| !old.file().is_some_and(newer));
        let changed = !saved.ini.is_empty() || !saved.files.is_empty() || !saved.foreign.is_empty();
        for row in &mut self.foreign_pending {
            row.move_after(saved.files.len(), saved.ini.len());
        }
        for what in saved.foreign.iter().filter_map(ForeignWaiting::hold) {
            self.remember_waiting_hold(what);
        }
        self.pending_ini.splice(0..0, saved.ini);
        self.ini_guards.extend(
            saved
                .ini_guards
                .into_iter()
                .filter(|(name, _)| saved.files.iter().any(|row| &row[0] == name)),
        );
        self.pending_files.splice(0..0, saved.files);
        self.foreign_pending.splice(0..0, saved.foreign);
        changed
    }

    fn remember_waiting_hold(&mut self, what: String) {
        if !self.missing_secrets.contains(&what) {
            #[cfg(target_os = "linux")]
            self.queued_only_holds.insert(what.clone());
            self.missing_secrets.push(what);
        }
    }

    /// Why this server may not be started: a password it had couldn't be read and hasn't been set since.
    /// A password ends its hold by being set; anything else is given up on the Overview page.
    pub(crate) fn start_hold(&self) -> Option<String> {
        if crate::launch::has_password_option(&self.extra_args) {
            return Some(crate::launch::PASSWORD_ARGUMENT_WARNING.into());
        }
        let set = |what: &str| {
            (what == ADMIN_PASSWORD && !self.rcon_password.is_empty()) || (what == JOIN_PASSWORD && !self.server_password.is_empty())
        };
        let mut missing: Vec<&str> = self.missing_secrets.iter().map(String::as_str).collect();
        self.kept.iter().filter_map(KeptSecret::hold).for_each(|what| missing.push(what));
        missing.retain(|what| !set(what));
        missing.dedup();
        (!missing.is_empty()).then(|| {
            format!(
                "{}{UNREAD}, so {} isn't started without it. Set it again, or choose to start without it, on the server's Overview page.",
                missing.join(" and "),
                self.name
            )
        })
    }

    /// A waiting edit of this setting that couldn't be read is replaced by a new value.
    /// Returns whether there was one.
    pub(crate) fn forget_waiting_key(&mut self, key: &str) -> bool {
        let (before, change) = (self.missing_secrets.len(), waiting_change(key));
        self.missing_secrets.retain(|what| !what.eq_ignore_ascii_case(&change));
        #[cfg(target_os = "linux")]
        self.queued_only_holds.retain(|what| !what.eq_ignore_ascii_case(&change));
        let replaced = before != self.missing_secrets.len();
        if replaced {
            self.foreign_pending
                .retain(|row| !row.key().is_some_and(|other| other.trim().eq_ignore_ascii_case(key.trim())));
        }
        replaced
    }

    /// The operator starts this server without what couldn't be read, or has set it again, so it is no longer kept
    /// or waited for.
    pub(crate) fn give_up_missing(&mut self) {
        self.foreign_pending.retain(|row| {
            !row.key()
                .and_then(waiting_password)
                .is_some_and(|what| self.missing_secrets.iter().any(|missing| missing.eq_ignore_ascii_case(&what)))
        });
        self.missing_secrets.clear();
        #[cfg(target_os = "linux")]
        self.queued_only_holds.clear();
        self.kept.retain(|kept| kept.hold().is_none());
    }

    /// A new profile can't open the source's opaque fields with its new identity.
    #[cfg(target_os = "linux")]
    pub(crate) fn omit_unreadable_copy_fields(&mut self) -> Vec<String> {
        let mut omitted = Vec::new();
        for kept in std::mem::take(&mut self.kept) {
            if !self.still_kept(&kept) {
                continue;
            }
            self.secret(kept.field).clear();
            if let Some((_, what, _)) = PASSWORDS.iter().find(|(field, ..)| *field == kept.field) {
                self.remember_waiting_hold((*what).to_owned());
                omitted.push((*what).to_owned());
            } else {
                omitted.push("The webhook URL".into());
            }
        }
        for row in std::mem::take(&mut self.foreign_pending) {
            if let Some(key) = row.key() {
                if let Some(what) = waiting_password(key) {
                    self.remember_waiting_hold(what);
                }
                omitted.push(waiting_change(key));
            } else if let Some(file) = row.file() {
                omitted.push(format!("The waiting {file} file"));
            }
        }
        self.from_ini.clear();
        self.queued_only_holds.clear();
        omitted
    }

    fn secret(&mut self, field: &str) -> &mut String {
        match field {
            "rcon_password" => &mut self.rcon_password,
            "server_password" => &mut self.server_password,
            _ => &mut self.webhook_url,
        }
    }

    /// Whether `kept` still goes back into its field: nothing was set in its place.
    fn still_kept(&mut self, kept: &KeptSecret) -> bool {
        let current = self.secret(kept.field);
        kept.stand_in.as_ref().map_or(current.is_empty(), |stand_in| current == stand_in)
    }

    /// The operator set this password, even to the value in use: nothing is waited for in its place any more.
    /// Returns whether something was.
    pub(crate) fn password_set(&mut self, field: &str) -> bool {
        let before = self.kept.len();
        self.kept.retain(|kept| kept.field != field || kept.stand_in.is_none());
        self.from_ini.retain(|from| from != field);
        before != self.kept.len()
    }

    /// What this server's own settings file has for the passwords it is held for. Reads the disk, so never with the
    /// settings held.
    pub(crate) fn stand_ins(servers: &[Server], index: usize) -> Vec<(&'static str, String)> {
        let server = &servers[index];
        let held: Vec<_> = PASSWORDS
            .into_iter()
            .zip([&server.rcon_password, &server.server_password])
            .filter(|((_, what, _), current)| {
                current.is_empty()
                    && (server.missing_secrets.iter().any(|missing| missing == what)
                        || server.kept.iter().any(|kept| kept.hold() == Some(*what)))
            })
            .map(|(password, _)| password)
            .collect();
        if held.is_empty() {
            return Vec::new();
        }
        let dirs: Vec<PathBuf> = servers.iter().map(Server::ini_dir).collect();
        let text = own_game_text(&server.folder, index, &dirs);
        held.into_iter()
            .filter_map(|(field, _, key)| Some((field, game_password(&text, key)?)))
            .collect()
    }

    /// Uses `value`, from `stand_ins`, for a password this server is held for. Returns what it was held for.
    pub(crate) fn take_stand_in(&mut self, field: &str, value: String) -> Option<&'static str> {
        let (field, what, _) = PASSWORDS.into_iter().find(|(name, ..)| *name == field)?;
        let missing = self.missing_secrets.iter().any(|missing| missing == what);
        if !self.secret(field).is_empty() || !(missing || self.kept.iter().any(|kept| kept.hold() == Some(what))) {
            return None;
        }
        self.missing_secrets.retain(|missing| missing != what);
        #[cfg(target_os = "linux")]
        self.queued_only_holds.remove(what);
        for kept in self.kept.iter_mut().filter(|kept| kept.field == field) {
            kept.stand_in = Some(value.clone());
            self.from_ini.push(field.to_string());
        }
        *self.secret(field) = value;
        Some(what)
    }

    /// Takes a kept secret that could be opened after all. One the game's own stands in for isn't switched to.
    pub(crate) fn take_opened(&mut self, kept: &KeptSecret, plain: &str) -> Option<Opened> {
        if !self.kept.contains(kept) || !self.still_kept(kept) {
            return None;
        }
        let what = if kept.field == "rcon_password" {
            ADMIN_PASSWORD
        } else {
            JOIN_PASSWORD
        };
        if kept.stand_in.as_ref().is_some_and(|stand_in| stand_in != plain) {
            return Some(Opened::Differs(what));
        }
        self.kept.retain(|other| other != kept);
        self.from_ini.retain(|field| field != kept.field);
        let held = kept.hold();
        *self.secret(kept.field) = plain.to_string();
        held.map(Opened::InUse)
    }

    /// Settings saved before a new alert existed have no rule for it yet.
    fn after_load(&mut self) {
        let rules = crate::webhooks::default_rules();
        let saved = self.alerts.len().min(rules.len());
        self.alerts.extend_from_slice(&rules[saved..]);
        let mut seen = std::collections::HashSet::new();
        self.manual_times.retain(|time| seen.insert(time.clone()));
    }

    /// This server's settings for a backup. Passwords stay out, as backups get copied around.
    pub fn settings_json(&self) -> serde_json::Result<String> {
        let mut saved = self.clone();
        saved.extra_args = crate::launch::clean_extra_args(&saved.extra_args);
        saved.rcon_password.clear();
        saved.server_password.clear();
        saved.webhook_url.clear();
        saved.folder.clear();
        saved.inherited_cluster_dir.clear();
        saved.backup_dir.clear();
        saved.admin_list_written.clear();
        saved.admin_link_written = false;
        saved.manage_admins = false;
        saved.admins.clear();
        // Approval to auto-update a branch or start without plugins belongs to this installation.
        saved.steam_auto_branch = None;
        saved.api_cache_fallback = false;
        saved.rollback_manifest.clear();
        saved.history = Arc::default();
        saved.pending_files.clear();
        saved.ini_guards.clear();
        saved.pending_ini.clear();
        saved.missing_secrets.clear();
        saved.from_ini.clear();
        serde_json::to_string_pretty(&saved)
    }

    /// Settings from a backup, keeping what describes this copy of the server rather than how it
    /// should run: where it lives, what's installed, who has played and its passwords.
    pub fn with_settings_of(&self, mut saved: Server) -> Server {
        saved.name.clone_from(&self.name);
        saved.folder.clone_from(&self.folder);
        saved.inherited_cluster_dir.clone_from(&self.inherited_cluster_dir);
        saved.backup_dir.clone_from(&self.backup_dir);
        saved.endpoint.clone_from(&self.endpoint);
        saved.tool_access = self.tool_access;
        saved.manage_admins = self.manage_admins;
        saved.admins.clone_from(&self.admins);
        saved.tab_order = self.tab_order;
        saved.ark_version.clone_from(&self.ark_version);
        saved.ark_version_stamp = self.ark_version_stamp;
        saved.api_version.clone_from(&self.api_version);
        saved.api_cache_fallback = self.api_cache_fallback;
        saved.steam_auto_branch.clone_from(&self.steam_auto_branch);
        saved.rollback_manifest.clone_from(&self.rollback_manifest);
        saved.admin_link_written = self.admin_link_written;
        saved.admin_list_written.clone_from(&self.admin_list_written);
        saved.pending_files.clone_from(&self.pending_files);
        saved.ini_guards.clone_from(&self.ini_guards);
        saved.pending_ini.clone_from(&self.pending_ini);
        saved.foreign_pending.clone_from(&self.foreign_pending);
        saved.history = self.history.clone();
        saved.rcon_password.clone_from(&self.rcon_password);
        saved.server_password.clone_from(&self.server_password);
        saved.missing_secrets.clone_from(&self.missing_secrets);
        #[cfg(target_os = "linux")]
        saved.queued_only_holds.clone_from(&self.queued_only_holds);
        saved.kept.clone_from(&self.kept);
        saved.from_ini.clone_from(&self.from_ini);
        saved.webhook_url.clone_from(&self.webhook_url);
        // A one-time wipe armed when the backup was made has run since.
        (
            saved.wipe_tinker_exploit,
            saved.wipe_tinker_exploit_no_dinos,
            saved.clear_item_traits,
        ) = (self.wipe_tinker_exploit, self.wipe_tinker_exploit_no_dinos, self.clear_item_traits);
        saved.next_wipe.clone_from(&self.next_wipe); // the backup's may have been used up since
        saved.after_load();
        saved.fix_live_settings();
        saved
    }

    /// The last part of the server's folder path.
    pub fn folder_name(&self) -> String {
        Path::new(&self.folder)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// Moves a wipe date that has come on to the next, in settings copied or brought back from elsewhere:
    /// it may have been used up since, and they never wipe a world the day they arrive. True when it moved.
    pub fn skip_due_wipe(&mut self, today: chrono::NaiveDate) -> bool {
        let due = self
            .next_wipe
            .as_deref()
            .and_then(|date| chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok())
            .is_some_and(|date| date <= today);
        if due {
            self.next_wipe = Some(
                crate::schedule::next_wipe(today, self.wipe_day, self.wipe_frequency, self.wipe_weeks)
                    .format("%Y-%m-%d")
                    .to_string(),
            );
        }
        due
    }

    /// Where mods keep their own data.
    pub fn save_games_dir(&self) -> PathBuf {
        self.game_dir().join("Saved").join("SaveGames")
    }

    pub fn log_file(&self) -> PathBuf {
        self.logs_dir().join("ShooterGame.log")
    }

    /// The log the server is writing now. It can use either of two files.
    pub fn current_log(&self) -> PathBuf {
        let first = self.log_file();
        let second = first.with_file_name("ShooterGame_2.log");
        let written = |path: &Path| fs::metadata(path).and_then(|m| m.modified()).ok();
        if written(&second) > written(&first) {
            second
        } else {
            first
        }
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.game_dir().join("Saved").join("Logs")
    }

    /// The game's own record of the mods it has installed.
    pub fn mods_data_dir(&self) -> PathBuf {
        self.win64().join("ShooterGame").join("ModsUserData")
    }

    pub fn mods_dir(&self) -> PathBuf {
        self.win64().join("ShooterGame").join("Mods").join("83374")
    }

    /// Folder name for the map's saves. Some maps, and every custom map, differ from the map name.
    fn map_folder(&self) -> String {
        match self.map.trim() {
            "ScorchedEarthRM_WP" => "ScorchedEarthExpansion".to_string(),
            map @ "BobsMissions_WP" => map.replace("_WP", ""),
            map if self.custom_map => map.replace("_WP", ""),
            map => map.to_string(),
        }
    }

    /// A blank or path-like map would point the save folder at everything, not one world. Neither
    /// would a name that leaves nothing once its suffix is cut, as a custom map `_WP` does.
    pub(crate) fn safe_map_name(&self) -> bool {
        let map = self.map.trim();
        // A space, ? or quote would end the name early on the command line.
        !map.is_empty()
            && !map.contains(['/', '\\', '?', '"'])
            && !map.contains(char::is_whitespace)
            && !map.contains("..")
            && single_folder(&self.map_folder())
    }

    /// Whether the folder of this server's world is known. Not with a `?AltSaveDirectoryName=` this app can't
    /// follow: the map's usual folder then holds a world the server doesn't use, so nothing may touch it.
    pub fn safe_map(&self) -> bool {
        self.safe_map_name() && !crate::launch::alt_save_unusable(&self.extra_args)
    }

    /// A `?AltSaveDirectoryName=` launch option, such as an import brings, takes the place of SavedArks, and the
    /// game keeps a folder for each map in it: `plain` saves Saved\plain\TheIsland_WP\TheIsland_WP.ark and `a/b`
    /// Saved\a\b\TheIsland_WP\TheIsland_WP.ark (seen on a live server, build 26672069; plain names also in
    /// https://ark.wiki.gg/wiki/Server_configuration).
    pub fn saves_dir(&self) -> PathBuf {
        let root = crate::launch::alt_save_folder(&self.extra_args).unwrap_or_else(|| "SavedArks".into());
        self.game_dir().join("Saved").join(root).join(self.map_folder())
    }

    /// The folder of this server's world and the one in SavedArks earlier versions of this app kept the world of a
    /// server with a `?AltSaveDirectoryName=` in, when each holds a world of its own. Reads the disk, so never call
    /// it under the settings lock.
    pub(crate) fn two_worlds(&self) -> Option<(PathBuf, PathBuf)> {
        let alt = crate::launch::alt_save_folder(&self.extra_args)?;
        let world = format!("{}.ark", self.map.trim());
        let (now, old) = (self.saves_dir(), self.game_dir().join("Saved").join("SavedArks").join(alt));
        // One that can't be looked at counts as there.
        let holds = |folder: &Path| !matches!(fs::symlink_metadata(folder.join(&world)), Err(e) if e.kind() == io::ErrorKind::NotFound);
        // One file reached by two names is one world.
        let id = |folder: &Path| {
            fs::File::open(folder.join(&world))
                .and_then(|file| crate::paths::FileId::of(&file))
                .ok()
        };
        (now != old && holds(&now) && holds(&old) && id(&now).is_none_or(|now| id(&old) != Some(now))).then_some((now, old))
    }

    /// The most minutes allowed between backups, which is less with advanced backups on.
    pub fn longest_backup_period(&self) -> u32 {
        if self.advanced_backups {
            60
        } else {
            1440
        }
    }

    /// Minutes between backups. A saved value can be over the limit if the setting was switched later.
    pub fn backup_period(&self) -> u32 {
        self.backup_minutes.clamp(15, self.longest_backup_period())
    }

    /// A chosen folder, or next to the usual saves. With a `?AltSaveDirectoryName=` still where this app has always
    /// kept them, so they stay found wherever the world is, and outside what a wipe of it takes.
    pub fn backups_dir(&self) -> PathBuf {
        self.backups_dir_in(&self.backup_dir)
    }

    pub(crate) fn backups_dir_in(&self, base: &str) -> PathBuf {
        let folder = crate::launch::alt_backup_folder(&self.extra_args).unwrap_or_else(|| self.map_folder());
        if base.trim().is_empty() {
            self.game_dir().join("Saved").join("SavedArks").join(folder)
        } else {
            PathBuf::from(base).join(folder)
        }
    }

    /// How many settings backups the setting asks to keep, within the allowed range.
    pub fn settings_keep_setting(&self) -> usize {
        self.settings_backup_keep
            .clamp(*crate::backup::SETTINGS_KEEP.start(), *crate::backup::SETTINGS_KEEP.end()) as usize
    }

    /// How many profile backups of each player the setting asks to keep, within the allowed range.
    pub fn player_keep_setting(&self) -> usize {
        self.player_backup_keep
            .clamp(*crate::backup::PLAYER_KEEP.start(), *crate::backup::PLAYER_KEEP.end()) as usize
    }

    pub fn mod_name(&self, id: u64) -> String {
        self.mod_names.get(&id).cloned().unwrap_or_else(|| format!("Mod {id}"))
    }

    /// Records a sighting of a player, newest first, capped so the file can't grow forever.
    pub fn remember_player(&mut self, name: &str, id: &str, new_session: bool) {
        let now = chrono::Local::now().format("%Y-%m-%d %H:%M").to_string();
        let history = Arc::make_mut(&mut self.history);
        match history.iter().position(|h| h.id == id) {
            Some(i) => {
                let mut entry = history.remove(i);
                entry.name = name.to_string();
                entry.last_seen = now;
                entry.sessions += u32::from(new_session);
                history.insert(0, entry);
            }
            None => history.insert(
                0,
                HistoryEntry {
                    name: name.into(),
                    profile: String::new(),
                    id: id.into(),
                    first_seen: now.clone(),
                    last_seen: now,
                    sessions: 1,
                },
            ),
        }
        history.truncate(HISTORY_LIMIT);
    }

    /// Keeps a player's in-game name. Says whether anything changed, as chat repeats it on every line.
    pub fn remember_profile(&mut self, id: &str, profile: &str) -> bool {
        let Some(at) = self.history.iter().position(|h| h.id == id && h.profile != profile) else {
            return false;
        };
        Arc::make_mut(&mut self.history)[at].profile = profile.to_string();
        true
    }
}

#[cfg(target_os = "linux")]
impl Serialize for Server {
    fn serialize<S: serde::Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        crate::secure::with_server_endpoint(&self.endpoint, || Server::serialize(self, to))
    }
}

#[cfg(target_os = "linux")]
impl<'de> Deserialize<'de> for Server {
    fn deserialize<D: serde::Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        // The endpoint may follow its secrets in JSON. Set the scope at Server's serde boundary
        // so config, history, and standalone reads all use the same id.
        let raw = serde_json::Value::deserialize(from)?;
        let endpoint = raw.get("endpoint").and_then(serde_json::Value::as_str).unwrap_or_default();
        crate::secure::with_server_endpoint(endpoint, || Server::deserialize(&raw)).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NamedHook {
    pub name: String,
    #[serde(with = "crate::secure::hook_url")]
    pub url: String,
    /// As `Config::kept`, for this link.
    #[serde(skip)]
    pub(crate) kept: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RconProfile {
    pub name: String,
    pub host: String,
    pub port: u16,
    #[serde(with = "crate::secure::rcon_profile_password")]
    pub password: String,
    /// As `Config::kept`, for this password.
    #[serde(skip)]
    pub(crate) kept: String,
}

/// Who may use a bot command besides server administrators.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct BotPermission {
    pub roles: Vec<String>,
    pub users: Vec<String>,
}

/// A named key for remote tools, like ASA Dedicated Manager's access tokens.
/// Kept encrypted like the web password, and shown in full only when made.
#[derive(Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct ApiKey {
    pub description: String,
    #[serde(with = "crate::secure::api_key")]
    pub key: String,
    /// Seconds since 1970.
    pub created: i64,
    /// Seconds since 1970, or 0 when it has never been used.
    pub last_used: i64,
    /// What the key may do, as a position in `TOOL_ACCESS`: `WATCH_ONLY` or `CONTROL`. Any other value matches nothing.
    /// A key saved before there were levels had full rights, so it keeps them.
    #[serde(default = "control")]
    pub access: u8,
    /// As `Config::kept`, for this key.
    #[serde(skip)]
    pub(crate) kept: String,
}

/// Whether a key at this level gets in at all.
pub fn usable_access(access: u8) -> bool {
    (WATCH_ONLY..=CONTROL).contains(&access)
}

/// The row a key's secret is judged by, of the rows that `holds` it: a usable one with the lowest level, so a secret
/// saved twice never gets more than its lowest, whatever the order; one that isn't usable only when no usable row
/// holds it. Every row is compared, so the time doesn't say which one was close.
pub(crate) fn held_key(keys: &[ApiKey], holds: impl Fn(&ApiKey) -> bool) -> Option<usize> {
    let rank = |key: &ApiKey| if usable_access(key.access) { key.access } else { u8::MAX };
    let mut found: Option<usize> = None;
    for (at, key) in keys.iter().enumerate() {
        // A key that couldn't be decrypted is empty and must never match.
        if holds(key) & !key.key.is_empty() && found.is_none_or(|was| rank(key) < rank(&keys[was])) {
            found = Some(at);
        }
    }
    found
}

/// The longest description a key can have.
pub const MAX_KEY_NAME: usize = 60;

/// One remembered mod browser search: the words, the sort and how many were found.
#[derive(Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct ModSearch {
    pub term: String,
    pub sort: u32,
    pub results: u32,
}

/// Searches remembered (the original keeps 20 and shows 15).
pub const MOD_SEARCHES_KEPT: usize = 20;
pub const MOD_SEARCHES_SHOWN: usize = 15;
/// Browser page sizes. The original offers 12, 24, 48 and 96; CurseForge answers at most 50 a page, so 96 is left out.
pub const MOD_PAGE_SIZES: [u32; 3] = [12, 24, 48];

/// How settings files open. Settings save a position.
pub const EDITOR_MODES: [&str; 2] = ["A program I choose", "Windows default app"];

/// A new Watch only key (32 letters and digits from the secure random source), or `None` without a description.
pub fn new_api_key(description: &str) -> Option<ApiKey> {
    let description: String = description.trim().chars().take(MAX_KEY_NAME).collect();
    let key = crate::secure::to_hex(&crate::secure::random_bytes(16));
    (!description.is_empty()).then(|| ApiKey {
        description,
        key,
        created: chrono::Utc::now().timestamp(),
        access: WATCH_ONLY,
        ..ApiKey::default()
    })
}

pub(crate) const UPDATE_PROJECT: &str = "Lisood/ark-server-hub";
pub(crate) const DEFAULT_START_MEMORY_GIB: u32 = 4;
pub(crate) const MAX_START_MEMORY_GIB: u32 = 1024;
pub(crate) const MAX_PARALLEL_STARTS: u32 = 12;
pub(crate) const MAX_ROLLING_STOPS: u32 = 3;

/// Per-install desktop preferences. This contains no executable URLs or credentials.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginChecks {
    pub automatic: bool,
    pub pinned: BTreeMap<String, String>,
    pub skipped: BTreeMap<String, String>,
}

fn take_draft_bytes(remaining: &mut u64, file: &[String; 2]) -> bool {
    match remaining.checked_sub(file[1].len() as u64) {
        Some(left) if left > 0 => {
            *remaining = left;
            true
        }
        _ => {
            *remaining = 0;
            false
        }
    }
}

// Compressed rows can be small even when their plaintext is large. Charge each server
// as it is decoded, before serde accumulates the rest of a potentially long list.
fn bounded_servers<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Vec<Server>, D::Error> {
    struct Servers;
    impl<'de> serde::de::Visitor<'de> for Servers {
        type Value = Vec<Server>;
        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a list of servers")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut rows: A) -> Result<Self::Value, A::Error> {
            let mut servers = Vec::new();
            let mut remaining = MAX_SETTINGS;
            while let Some(server) = rows.next_element::<Server>()? {
                if !server.pending_files.iter().all(|file| take_draft_bytes(&mut remaining, file)) {
                    return Err(serde::de::Error::custom(TOO_LARGE));
                }
                servers.push(server);
            }
            Ok(servers)
        }
    }
    from.deserialize_seq(Servers)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    #[serde(deserialize_with = "bounded_servers")]
    pub servers: Vec<Server>,
    pub steamcmd_path: String,
    pub servers_folder: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub update_cache_parent: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub default_cluster_dir: String,
    #[serde(with = "crate::secure::curseforge_key")]
    pub curseforge_key: String,
    #[serde(with = "crate::secure::discord_token")]
    pub discord_token: String,
    pub status_channel: String,
    pub bot_permissions: BTreeMap<String, BotPermission>,
    /// The window as it was last left, in screen units, and the server that was open.
    #[serde(deserialize_with = "saved_pair")]
    pub window_size: Option<[f32; 2]>,
    pub window_maximized: bool,
    /// Where the window's top left corner was, in screen pixels, as screens can differ in scale.
    #[serde(deserialize_with = "saved_pair")]
    pub window_pos: Option<[f32; 2]>,
    pub last_server: String,
    pub hooks: Vec<NamedHook>,
    pub rcon_profiles: Vec<RconProfile>,
    pub rcon_commands: Vec<String>,
    pub shared_profiles: Vec<SharedProfile>,
    pub eos_client_id: String,
    #[serde(with = "crate::secure::eos_client_secret")]
    pub eos_client_secret: String,
    pub eos_deployment: String,
    /// The local port the game fetches live settings and admin lists from.
    pub dynamic_port: u16,
    pub shutdown_reason: String,
    pub shared_cache: bool,
    pub smart_copy: bool,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub plugin_checks: BTreeMap<String, PluginChecks>,
    pub update_on_start_all: bool,
    pub update_retries: u32,
    pub restart_countdown: u32,
    /// Per server id, the scheduled restart (seconds since 1970) already made or called off ahead of its
    /// time, so it isn't made again when the app reopens before then. Empty but for those minutes.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub restarts_handled: BTreeMap<String, i64>,
    /// Per server id and map, the world as the owner last chose it, so a smaller one isn't taken for a loss.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub world_marks: BTreeMap<String, WorldMark>,
    /// Per server id and map, the worlds that may have been lost, seen as the server started, oldest first.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub lost_worlds: BTreeMap<String, Vec<SeenWorld>>,
    /// Per server id, when this app last cleared the wild dinos, in seconds since 1970, for a day.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub dinos_cleared: BTreeMap<String, i64>,
    /// When this app first looked for worlds that shrank, in seconds since 1970. Wipes made before left no mark.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worlds_watched_since: Option<i64>,
    /// Per server id, the last start that passed one-time switches.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub one_shot_runs: BTreeMap<String, OneShotRun>,
    /// Per server id, why it is down. Gone once it runs again.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub down_marks: BTreeMap<String, DownMark>,
    /// Per server id, the game build automatic updates stay off, as it failed on the first installation of Update all.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub held_builds: BTreeMap<String, HeldBuild>,
    pub auto_start_pause_minutes: u32,
    pub countdown_broadcast: bool,
    pub countdown_chat: bool,
    pub stop_texts: StopTexts,
    pub stop_countdown: bool,
    pub stop_minutes: u32,
    pub stop_update: bool,
    pub run_as_admin: bool,
    /// Off leaves CPUs and priority to Windows, keeping each server's choices for later.
    pub use_cpu_settings: bool,
    /// Windows opens this app at sign-in through a scheduled task with administrator rights.
    pub login_task: bool,
    /// OpenGL couldn't draw the window last time, so it opens straight with DirectX, or with
    /// Mesa where DirectX has no graphics card to use.
    pub directx: bool,
    /// The home page's note that Mesa couldn't be downloaded was hidden by hand.
    pub mesa_tip_hidden: bool,
    pub window_state: u8,
    pub editor_path: String,
    pub editor_args: String,
    pub repeatable_settings: Vec<String>,
    pub global_messages: Vec<Message>,
    pub global_messages_enabled: bool,
    pub check_certificates: bool,
    /// The GitHub project (`owner/name`) new versions of this app are published to. Empty is off.
    pub update_project: String,
    /// Include pre-release builds when checking for updates.
    pub update_test_releases: bool,
    pub bot_enabled: bool,
    /// The only Discord server the bot takes commands from.
    pub bot_guild: String,
    pub bot_folder_names: bool,
    /// Shows `[folder] name` in Discord. Takes priority over `bot_folder_names`.
    pub bot_folder_and_name: bool,
    pub web_port: u16,
    pub show_console_on_start: bool,
    pub allow_mod_dev: bool,
    pub web_user: String,
    /// Other names the page may be opened by on this PC, as behind a proxy or tunnel here. Apart by commas or spaces.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub web_hosts: String,
    pub allow_force_kill: bool,
    pub skip_countdown_if_empty: bool,
    pub skip_messages_if_empty: bool,
    /// Legacy wire name for managed starts. False keeps the existing unrestricted opt-out.
    pub one_start_at_a_time: bool,
    /// Minimum available memory before each start. Zero skips the check and keeps serial starts.
    pub start_memory_gib: u32,
    /// Upper bound, including maps still loading. One restores strict serial startup.
    pub max_parallel_starts: u32,
    /// Scheduled restarts on different servers take turns instead of running together.
    pub one_restart_at_a_time: bool,
    pub redownload_mods_after_update: bool,
    pub restart_after_ip_change: bool,
    pub always_validate: bool,
    #[serde(deserialize_with = "saved_scale")]
    pub ui_scale: f32,
    /// Keep this window above other windows.
    pub always_on_top: bool,
    /// Shows server names in the side rail, not just their initials.
    pub rail_wide: bool,
    /// Stops servers being dragged into a new order by accident.
    pub tabs_locked: bool,
    /// Start with the settings editor locked while a server is running.
    pub lock_while_running: bool,
    /// Minutes without an answer before a running server counts as not responding. 0 is off.
    pub server_timeout_minutes: u32,
    pub check_duplicate_sessions: bool,
    /// Says when alerts are on but have no working link. Off for good once that is told not to show again.
    pub check_alert_links: bool,
    /// Shows stars instead of this PC's public address, for streaming or screenshots.
    pub hide_public_ip: bool,
    pub display_ini_changes: bool,
    pub ini_change_warning: bool,
    /// A position in `EDITOR_MODES`.
    pub editor_mode: u8,
    /// How server tabs and the title bar name a server, as positions in `TAB_STYLES`.
    pub tab_style: u8,
    pub title_style: u8,
    pub web_enabled: bool,
    pub web_lan: bool,
    #[serde(with = "crate::secure::web_password")]
    pub web_password: String,
    /// Named keys for remote tools, beside the shared password.
    pub api_keys: Vec<ApiKey>,
    /// AI assistants and scripts may connect through this user's pipe while the app is open.
    pub cli_enabled: bool,
    /// Tools may also run risky actions on servers they control.
    pub cli_allow_risky: bool,
    /// Mods starred in the browser, in the order they were starred.
    pub favourite_mods: Vec<u64>,
    /// Recent mod browser searches, newest first, at most `MOD_SEARCHES_KEPT`.
    pub mod_searches: Vec<ModSearch>,
    /// Mods per browser page: one of `MOD_PAGE_SIZES`.
    pub mod_page_size: u32,
    /// Shows browser results as one line each instead of cards.
    pub mod_compact: bool,
    /// The year of the usual event dates these settings were last given, so dates the owner sets afterwards are
    /// theirs to keep. Zero in settings saved before it was recorded.
    #[serde(default)]
    pub event_dates_year: i32,
    /// Set when the settings couldn't be loaded, to tell the user once.
    #[serde(skip)]
    pub load_problem: Option<String>,
    /// The places of the servers whose due wipe was moved on as earlier settings came back, until that is reported.
    #[serde(skip)]
    pub skipped_wipes: Vec<usize>,
    /// Countdowns had neither server chat nor broadcast on, so chat was switched on, until that is reported.
    #[serde(skip)]
    pub countdowns_were_silent: bool,
    /// Why the recovery screen is needed: no settings could be loaded.
    #[serde(skip)]
    pub recovery: Option<String>,
    /// The settings file is waiting for a choice on the recovery screen, so nothing may overwrite it.
    #[serde(skip)]
    pub no_save: bool,
    /// A saved secret or waiting edit couldn't be read, so it loaded blank. Told to the bell once there is one.
    #[serde(skip)]
    pub lost_secrets: bool,
    /// The app's own secrets (`app_secrets`) as they were saved, where they are sealed and couldn't be opened. Saves
    /// write them back until they are set again or forgotten.
    #[serde(skip)]
    pub(crate) kept: [String; 4],
}

impl Default for Config {
    fn default() -> Self {
        Self {
            servers: Vec::new(),
            steamcmd_path: String::new(),
            servers_folder: String::new(),
            update_cache_parent: String::new(),
            default_cluster_dir: String::new(),
            curseforge_key: String::new(),
            discord_token: String::new(),
            status_channel: String::new(),
            bot_permissions: BTreeMap::new(),
            hooks: Vec::new(),
            rcon_profiles: Vec::new(),
            shared_profiles: Vec::new(),
            eos_client_id: String::new(),
            eos_client_secret: String::new(),
            eos_deployment: String::new(),
            dynamic_port: 8765,
            rcon_commands: Vec::new(),
            shutdown_reason: crate::engine::DEFAULT_REASON.into(),
            shared_cache: true,
            smart_copy: true,
            plugin_checks: BTreeMap::new(),
            update_on_start_all: false,
            update_retries: 5,
            restart_countdown: 15,
            restarts_handled: BTreeMap::new(),
            world_marks: BTreeMap::new(),
            lost_worlds: BTreeMap::new(),
            dinos_cleared: BTreeMap::new(),
            worlds_watched_since: None,
            one_shot_runs: BTreeMap::new(),
            down_marks: BTreeMap::new(),
            held_builds: BTreeMap::new(),
            auto_start_pause_minutes: 20,
            window_size: None,
            window_maximized: false,
            window_pos: None,
            last_server: String::new(),
            countdown_broadcast: false,
            countdown_chat: true,
            stop_texts: StopTexts::default(),
            stop_countdown: true,
            stop_minutes: 15,
            stop_update: false,
            run_as_admin: false,
            use_cpu_settings: true,
            login_task: false,
            directx: false,
            mesa_tip_hidden: false,
            window_state: 0,
            editor_path: "notepad.exe".into(),
            editor_args: "{file}".into(),
            repeatable_settings: crate::ini::REPEATABLE.iter().map(|s| (*s).to_string()).collect(),
            global_messages: Vec::new(),
            global_messages_enabled: false,
            check_certificates: true,
            update_project: String::new(),
            update_test_releases: false,
            bot_enabled: true,
            bot_guild: String::new(),
            bot_folder_names: false,
            bot_folder_and_name: false,
            web_port: 8766,
            show_console_on_start: false,
            allow_mod_dev: false,
            web_user: "admin".into(),
            web_hosts: String::new(),
            allow_force_kill: false,
            skip_countdown_if_empty: false,
            skip_messages_if_empty: false,
            one_start_at_a_time: true,
            start_memory_gib: DEFAULT_START_MEMORY_GIB,
            max_parallel_starts: MAX_PARALLEL_STARTS,
            one_restart_at_a_time: false,
            redownload_mods_after_update: true,
            restart_after_ip_change: false,
            always_validate: false,
            ui_scale: 1.0,
            always_on_top: false,
            rail_wide: false,
            tabs_locked: false,
            lock_while_running: true,
            server_timeout_minutes: 0,
            check_duplicate_sessions: true,
            check_alert_links: true,
            hide_public_ip: false,
            display_ini_changes: false,
            ini_change_warning: false,
            editor_mode: 0,
            tab_style: 0,
            title_style: 6,
            web_enabled: false,
            web_lan: false,
            web_password: String::new(),
            api_keys: Vec::new(),
            cli_enabled: false,
            cli_allow_risky: false,
            favourite_mods: Vec::new(),
            mod_searches: Vec::new(),
            mod_page_size: MOD_PAGE_SIZES[0],
            mod_compact: false,
            event_dates_year: events::DATES_YEAR,
            load_problem: None,
            skipped_wipes: Vec::new(),
            countdowns_were_silent: false,
            recovery: None,
            no_save: false,
            lost_secrets: false,
            kept: Default::default(),
        }
    }
}

/// A folder under `variable`, or a throwaway one in tests so they can't touch real settings.
fn app_folder(variable: &str) -> PathBuf {
    crate::roots::folder(variable)
}

/// The name of the server in `others`, every other server's name and backup folder, whose backups land in the same
/// folder as `mine`, as with the same backup folder on the same map. Their pruning would delete each
/// other's. Compared as written (any case or slash) and on disk, where a junction or link can make two
/// names one folder. Whatever can't be told counts as shared, so nothing is pruned meanwhile: `mine`
/// not resolving, another server's folder on a drive that can't be reached, or one that can't be
/// read. Only a link to a folder that's gone is left out, as it holds nothing now, unless the nearest
/// folder of it that resolves overlaps `mine`. The lines returned say which. It reads the disk, so never
/// call it under the settings lock.
pub fn backup_sharer(mine: &Path, others: &[(String, PathBuf)]) -> (Option<String>, Vec<String>) {
    let written = |other: &Path| crate::engine::contains_folder(other, mine) && crate::engine::contains_folder(mine, other);
    let mut unchecked = Vec::new();
    let real = match crate::paths::Real::of(mine) {
        Ok(real) => real,
        // Whether another server's backups are in it can't be told, so nothing is pruned.
        Err(error) if !others.is_empty() => {
            unchecked.push(format!(
                "This server's backup folder, {}, couldn't be checked on disk ({error}), so old backups aren't pruned until it can be",
                mine.display()
            ));
            return (Some(UNCHECKED_SHARER.to_string()), unchecked);
        }
        Err(_) => return (None, unchecked),
    };
    let shared = others.iter().find(|(name, other)| {
        // On a drive or share that can't be reached now, it may turn out to be this very folder once it
        // can, so nothing is pruned until then.
        if !written(other) && !crate::paths::reachable(other) {
            unchecked.push(format!(
                "{name}'s backup folder, {}, can't be reached, so old backups aren't pruned until it can be",
                other.display()
            ));
            return true;
        }
        written(other)
            || crate::paths::compare(other, &real, |other, mine| other == mine).unwrap_or_else(|error| {
                // A link to a folder that's gone holds nothing now, so it can't be this one. Any other
                // error, as a folder that can't be read, may hide this very folder, so nothing is pruned.
                if error.kind() == std::io::ErrorKind::NotFound {
                    unchecked.push(format!(
                        "{name}'s backup folder, {}, leads nowhere ({error}), so it was left out of the check for a shared backup folder",
                        other.display()
                    ));
                    false
                } else {
                    unchecked.push(format!(
                        "{name}'s backup folder, {}, couldn't be checked on disk ({error}), so old backups aren't pruned until it can be",
                        other.display()
                    ));
                    true
                }
            })
    });
    (shared.map(|(name, _)| name.clone()), unchecked)
}

const EARLIER_BACK: &str = "Your earlier settings are back. The ones they replaced are in the settings history.";

fn write_staged(staged: &Path, bytes: &[u8]) -> io::Result<()> {
    #[cfg(test)]
    if tests::KEEP_FAILS.with(std::cell::Cell::get) {
        return Err(io::Error::other("the disk is full"));
    }
    atomic_write(staged, bytes)
}

/// Named by `backup_sharer` as the sharer when whose folder it is can't be told on disk.
const UNCHECKED_SHARER: &str = "a server whose backup folder couldn't be checked";

/// Where this app keeps its own files.
pub fn data_dir() -> PathBuf {
    app_folder("LOCALAPPDATA")
}

pub(crate) fn path() -> PathBuf {
    app_folder("APPDATA").join("config.json")
}

/// Publish within the same directory, making the move write-through on Windows.
#[cfg(windows)]
fn publish_file(source: &Path, target: &Path, replace: bool, retry: bool) -> io::Result<()> {
    use crate::paths::{wide_path, MoveFileExW};
    // Canonicalize the directory, not the leaf: a leaf could be a link, or not exist yet.
    // The resulting verbatim path also works when the directory exceeds MAX_PATH.
    let dir = folder_of(target);
    // Some RAM drives can't answer the final-path query, so fall back to the path as given.
    let dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let leaf = |path: &Path| {
        path.file_name()
            .map(|name| dir.join(name))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing file name"))
    };
    let source = wide_path(&leaf(source)?)?;
    let name = wide_path(&leaf(target)?)?;
    const MOVEFILE_REPLACE_EXISTING: u32 = 1;
    const MOVEFILE_WRITE_THROUGH: u32 = 8;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let flags = MOVEFILE_WRITE_THROUGH | if replace { MOVEFILE_REPLACE_EXISTING } else { 0 };
    // A backup program, indexer or editor can hold the file for a moment, so it's tried for about a second.
    let attempts = if retry { 10 } else { 1 };
    for tries_left in (0..attempts).rev() {
        // SAFETY: both paths are zero-terminated and live for the call.
        if unsafe { MoveFileExW(source.as_ptr(), name.as_ptr(), flags) } != 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        let held = matches!(error.raw_os_error(), Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION));
        if tries_left == 0 || !replace || !held || !fs::metadata(target).is_ok_and(|m| m.is_file() && !m.permissions().readonly()) {
            return Err(error);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    unreachable!("the last try returns")
}

/// Publish on directory descriptors: `renameat2(RENAME_NOREPLACE)` without `replace`, which never
/// takes a name that is in use, else a rename over it. Both folders are synced so the name lasts.
#[cfg(target_os = "linux")]
fn publish_file(source: &Path, target: &Path, replace: bool, _retry: bool) -> io::Result<()> {
    use std::os::fd::AsFd;
    let (from_dir, from) = crate::linux::fs::open_parent(source)?;
    let (to_dir, to) = crate::linux::fs::open_parent(target)?;
    if replace {
        crate::linux::fs::rename_replace(from_dir.as_fd(), from, to_dir.as_fd(), to)
    } else {
        crate::linux::fs::rename_noreplace(from_dir.as_fd(), from, to_dir.as_fd(), to)
    }
}

/// Publish within the same directory. Without `replace` a hard link takes the name, which the kernel
/// refuses when it is taken, before the temporary name goes. The folder is synced so the name lasts.
#[cfg(not(any(windows, target_os = "linux")))]
fn publish_file(source: &Path, target: &Path, replace: bool, _retry: bool) -> io::Result<()> {
    if replace {
        fs::rename(source, target)?;
    } else {
        fs::hard_link(source, target)?;
        fs::remove_file(source)?;
    }
    fs::File::open(folder_of(target))?.sync_all()
}

fn unique_snapshot(target: &Path, stem: &str, make: impl Fn(&Path) -> io::Result<()>) -> io::Result<PathBuf> {
    for number in 1..=u32::MAX {
        let name = if number == 1 {
            format!("{stem}.json")
        } else {
            format!("{stem}-{number}.json")
        };
        let copy = target.with_file_name(name);
        match make(&copy) {
            Ok(()) => return Ok(copy),
            Err(error)
                if error.kind() == io::ErrorKind::AlreadyExists
                    || (error.kind() == io::ErrorKind::PermissionDenied && fs::symlink_metadata(&copy).is_ok()) =>
            {
                continue
            }
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "no free settings snapshot name"))
}

/// Replaces a file in one step, so a crash or full disk can't leave half of it behind.
pub fn atomic_write(target: &Path, bytes: &[u8]) -> io::Result<()> {
    atomic_write_with(target, |file| file.write_all(bytes))
}

/// The staged file keeps its ownership and permissions when published.
pub(crate) fn atomic_write_private(target: &Path, bytes: &[u8]) -> io::Result<()> {
    atomic_write_then(
        target,
        crate::backup::protected_file,
        |file| file.write_all(bytes),
        |source| publish_file(source, target, true, true),
    )
}

fn create_scratch(path: &Path) -> io::Result<fs::File> {
    fs::File::options().write(true).create_new(true).open(path)
}

/// Syncs the staged bytes, checks the destination, then attempts to publish once.
pub(crate) fn atomic_write_once(target: &Path, bytes: &[u8], replace: bool, check: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    atomic_write_then(
        target,
        create_scratch,
        |file| file.write_all(bytes),
        |source| {
            check()?;
            publish_file(source, target, replace, false)
        },
    )
}

/// Streams into an exclusively created sibling and syncs before replacing `target`.
/// The destination's parent must exist. A writer or commit failure leaves the destination alone.
pub(crate) fn atomic_write_with(target: &Path, write: impl FnOnce(&mut fs::File) -> io::Result<()>) -> io::Result<()> {
    atomic_write_mode(target, true, write)
}

/// As `atomic_write_with`, but fails if anything already occupies the destination.
pub(crate) fn atomic_write_new_with(target: &Path, write: impl FnOnce(&mut fs::File) -> io::Result<()>) -> io::Result<()> {
    atomic_write_mode(target, false, write)
}

/// The process that made a staging file, going by its name: this version's, or the legacy format's `<file>.<pid>-<n>.tmp`
/// beside a settings file, where a leftover holds passwords.
fn staged_by(name: &str) -> Option<u32> {
    let middle = name.strip_suffix(".tmp")?;
    let middle = middle.strip_prefix(".arkhub-write-").or_else(|| {
        ["config.json", "config.bak", "Game.ini", "GameUserSettings.ini"]
            .iter()
            .find_map(|file| middle.strip_prefix(file)?.strip_prefix('.'))
    })?;
    let (pid, number) = middle.split_once('-')?;
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    (digits(pid) && digits(number)).then(|| pid.parse().ok())?
}

/// Whether `folder` isn't among the newest folders `swept`, which it then is. One long forgotten is only swept again.
fn not_swept(swept: &mut VecDeque<PathBuf>, folder: &Path) -> bool {
    const MOST: usize = 256;
    if swept.iter().any(|known| known == folder) {
        return false;
    }
    swept.push_back(folder.to_path_buf());
    if swept.len() > MOST {
        swept.pop_front();
    }
    true
}

/// Removes what a crash or power cut left beside `target`, on the first write to each folder: staging files
/// untouched for an hour whose process is gone.
fn sweep_staging(target: &Path) {
    static SWEPT: std::sync::Mutex<VecDeque<PathBuf>> = std::sync::Mutex::new(VecDeque::new());
    const OLDER: std::time::Duration = std::time::Duration::from_secs(3600);
    let folder = folder_of(target);
    if !not_swept(&mut crate::engine::lock(&SWEPT), folder) {
        return;
    }
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(staged_by) else {
            continue;
        };
        let stale = entry
            .metadata()
            .is_ok_and(|m| m.is_file() && m.modified().is_ok_and(|at| at.elapsed().is_ok_and(|age| age >= OLDER)));
        if stale && pid != std::process::id() && crate::process::Process::open_or_watch(pid).is_none() {
            let _ = fs::remove_file(entry.path());
        }
    }
    // Descriptor publication leaves `.arkhub-stage-*` siblings, unnamed by process, when cut short.
    #[cfg(target_os = "linux")]
    let _ = crate::linux::fs::sweep_staged_in(folder, OLDER);
}

/// Removes the `.arkhub-stage-*` files a crash cut short in the app's own folders (the settings
/// folder, its history and the data folder), untouched for at least `older_than`. The daemon calls
/// it with no wait while it holds the host lock, and loading the settings with a wait, as a desktop
/// holds no lock. Other folders are swept on their first write in a run. Returns how many went.
#[cfg(target_os = "linux")]
pub(crate) fn sweep_stage_leftovers(older_than: std::time::Duration) -> usize {
    let settings = path();
    [
        folder_of(&settings).to_path_buf(),
        settings.with_file_name(COPIES_FOLDER),
        data_dir(),
    ]
    .iter()
    .filter_map(|folder| crate::linux::fs::sweep_staged_in(folder, older_than).ok())
    .sum()
}

fn atomic_write_mode(target: &Path, replace: bool, write: impl FnOnce(&mut fs::File) -> io::Result<()>) -> io::Result<()> {
    atomic_write_checked(target, replace, write, |_| Ok(()))
}

fn atomic_write_checked(
    target: &Path,
    replace: bool,
    write: impl FnOnce(&mut fs::File) -> io::Result<()>,
    verify: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    atomic_write_then(target, create_scratch, write, |source| {
        verify(source)?;
        publish_file(source, target, replace, true)
    })
}

fn atomic_write_then(
    target: &Path,
    create: fn(&Path) -> io::Result<fs::File>,
    write: impl FnOnce(&mut fs::File) -> io::Result<()>,
    publish: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    sweep_staging(target);
    static NEXT: AtomicU64 = AtomicU64::new(0);
    write_from_candidates(
        (0..128).map(|_| {
            let number = NEXT.fetch_add(1, Ordering::Relaxed);
            target.with_file_name(format!(".arkhub-write-{}-{number}.tmp", std::process::id()))
        }),
        create,
        write,
        publish,
    )
}

fn write_from_candidates(
    candidates: impl IntoIterator<Item = PathBuf>,
    create: fn(&Path) -> io::Result<fs::File>,
    write: impl FnOnce(&mut fs::File) -> io::Result<()>,
    publish: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    struct Scratch(Option<PathBuf>);
    impl Drop for Scratch {
        fn drop(&mut self) {
            if let Some(path) = &self.0 {
                let _ = fs::remove_file(path);
            }
        }
    }
    for temp in candidates {
        let mut owned;
        let mut file = match create(&temp) {
            Ok(file) => file,
            Err(error)
                if error.kind() == io::ErrorKind::AlreadyExists
                    || (error.kind() == io::ErrorKind::PermissionDenied && fs::symlink_metadata(&temp).is_ok()) =>
            {
                continue
            }
            Err(error) => return Err(error),
        };
        owned = Scratch(Some(temp));
        // Drop the Windows file handle before publishing or cleaning up.
        let written = write(&mut file).and_then(|()| file.sync_all());
        drop(file);
        written?;
        publish(owned.0.as_deref().unwrap())?;
        // The temp name no longer belongs to this operation after a successful move.
        owned.0 = None;
        return Ok(());
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "no free staging file name"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum SaveOutcome {
    Persisted,
    Disabled,
}

impl SaveOutcome {
    /// Required before removing old files or a recovery stage.
    pub fn require_persisted(self) -> io::Result<()> {
        match self {
            Self::Persisted => Ok(()),
            Self::Disabled => Err(io::Error::other(
                "Saving settings is switched off until the settings file is recovered",
            )),
        }
    }
}

fn settings_bytes(config: &Config, limit: u64) -> io::Result<Vec<u8>> {
    let mut remaining = MAX_SETTINGS;
    if !config
        .servers
        .iter()
        .flat_map(|s| &s.pending_files)
        .all(|file| take_draft_bytes(&mut remaining, file))
    {
        return Err(io::Error::other(TOO_LARGE));
    }
    // Existing INI guards are already serialized and small queued files stay uncompressed (hex
    // ciphertext is at least twice the input). Reject queues that already cannot fit before sealing.
    let fixed = config.servers.iter().fold(0u64, |bytes, s| {
        let guards = s
            .ini_guards
            .values()
            .fold(0u64, |total, guard| total.saturating_add(guard.len() as u64));
        let uncompressed = s
            .pending_files
            .iter()
            .filter(|[_, text]| text.len() <= crate::secure::COMPRESS_THRESHOLD && crate::secure::kept(text).is_none())
            .fold(0u64, |total, [_, text]| total.saturating_add((text.len() as u64).saturating_mul(2)));
        bytes.saturating_add(guards).saturating_add(uncompressed)
    });
    if fixed >= limit {
        return Err(io::Error::other(TOO_LARGE));
    }
    struct Bounded(Vec<u8>, u64);
    impl Write for Bounded {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if (self.0.len() as u64).saturating_add(bytes.len() as u64) >= self.1 {
                return Err(io::Error::other(TOO_LARGE));
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    // The writer stamp commits atomically with the settings and a legacy writer drops it on save.
    #[derive(Serialize)]
    struct Settings<'a> {
        #[serde(flatten)]
        config: &'a Config,
        settings_last_writer: &'static str,
    }
    let mut written = Bounded(Vec::new(), limit);
    let config = config.with_kept();
    serde_json::to_writer_pretty(
        &mut written,
        &Settings {
            config: &config,
            settings_last_writer: SETTINGS_VERSION,
        },
    )?;
    Ok(written.0)
}

/// Reads a settings file as text, rejecting links/reparse points and enforcing `limit` when given.
fn read_settings_text(file: &Path, limit: Option<u64>) -> io::Result<String> {
    use std::io::Read;
    // Recovery can clean an oversized settings file, but must still bound memory.
    let limit = limit.unwrap_or(2 * MAX_SETTINGS);
    let opened = crate::ini::open_regular(file)?;
    if opened.metadata()?.len() >= limit {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    let mut bytes = Vec::new();
    opened.take(limit).read_to_end(&mut bytes)?;
    if bytes.len() as u64 >= limit {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    Ok(crate::ini::decode(&bytes))
}

impl Config {
    /// Keeps why the server `endpoint` is down, and lets go of what was kept for removed ones.
    pub(crate) fn mark_down(&mut self, endpoint: &str, mark: DownMark) {
        let servers = &self.servers;
        self.down_marks.retain(|id, _| servers.iter().any(|server| server.endpoint == *id));
        if !endpoint.is_empty() {
            self.down_marks.insert(endpoint.to_owned(), mark);
        }
    }

    /// Lets go of the held builds that are over at `now`, and says whether anything changed. One dated later than now is
    /// from before the clock was corrected, and counts from now on, or it could be held for as long as the clock was off.
    pub(crate) fn settle_held_builds(&mut self, now: i64, most: i64) -> bool {
        let before = self.held_builds.clone();
        let there = |id: &str| self.servers.iter().any(|server| server.endpoint == id);
        self.held_builds.retain(|id, held| {
            held.at = held.at.min(now);
            there(id) && there(&held.first) && now.saturating_sub(held.at) < most
        });
        self.held_builds != before
    }

    pub(crate) fn startup_parallelism(&self) -> u32 {
        if self.one_start_at_a_time && self.start_memory_gib > 0 {
            self.max_parallel_starts.clamp(1, MAX_PARALLEL_STARTS)
        } else {
            1
        }
    }

    pub(crate) fn rolling_warning(&self, count: usize, minutes: u32) -> Option<String> {
        if count < 2 || minutes == 0 || !(self.one_restart_at_a_time || self.one_start_at_a_time) {
            return None;
        }
        let total = count.saturating_mul(minutes as usize);
        Some(format!(
            "The countdowns don't all run at once, so warning the players of all {count} servers can take up to {total} minutes."
        ))
    }

    pub(crate) fn update_parallelism(&self) -> u32 {
        if self.one_restart_at_a_time {
            1
        } else {
            // Fast recovery of offline maps must never enlarge the group taken offline.
            self.startup_parallelism().min(MAX_ROLLING_STOPS)
        }
    }

    fn parse(file: &Path) -> Option<Self> {
        if fs::metadata(file).is_ok_and(|m| m.len() >= MAX_SETTINGS) {
            return None;
        }
        Self::parse_bounded(file, Some(MAX_SETTINGS)).ok()
    }

    fn parse_any_size(file: &Path) -> io::Result<Self> {
        Self::parse_bounded(file, None)
    }

    fn parse_bounded(file: &Path, limit: Option<u64>) -> io::Result<Self> {
        let mut config: Self = serde_json::from_str(&read_settings_text(file, limit)?)?;
        config.start_memory_gib = config.start_memory_gib.min(MAX_START_MEMORY_GIB);
        config.max_parallel_starts = config.max_parallel_starts.clamp(1, MAX_PARALLEL_STARTS);
        config.servers.iter_mut().for_each(Server::after_load);
        config.inherit_storage();
        Ok(config)
    }

    /// Asked before the window opens, and must leave a damaged file for `load` to deal with.
    // Only the Windows desktop reads these at start; the Linux desktop reads no Hub settings.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn wants_admin() -> bool {
        Self::admin_wanted(&path())
    }

    /// Follows what `load` is about to use: a chosen copy first, then the settings, then the last good copy.
    // Only the Windows desktop reads these at start; the Linux desktop reads no Hub settings.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn admin_wanted(target: &Path) -> bool {
        // A restore that was called off isn't what `load` is about to use.
        let staged = if target.with_file_name(CANCELLED_FILE).exists() {
            None
        } else {
            Self::parse(&target.with_file_name(STAGED_FILE))
        };
        let settings = staged.or_else(|| Self::parse(target)).or_else(|| Self::last_good(target));
        settings.is_some_and(|c| c.run_as_admin)
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn wants_directx() -> bool {
        Self::parse(&path()).is_some_and(|c| c.directx)
    }

    /// For when the remembered DirectX fails too, so the next copy tries OpenGL again.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn forget_directx() {
        Self::forget_directx_at(&path());
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    fn forget_directx_at(target: &Path) {
        crate::secure::take_unreadable();
        let config = Self::parse(target);
        if crate::secure::take_unreadable() {
            // Only `read` keeps a copy first, and the copy opened next is told to use OpenGL anyway.
            crate::engine::write_app_log(
                "app",
                "The settings hold secrets that can't be read here, so they weren't saved and DirectX may be tried first again.",
            );
            return;
        }
        if let Some(mut config) = config.filter(|c| c.directx) {
            config.keep_stand_ins(target);
            config.directx = false;
            if let Err(error) = config.save_at(target, MAX_SETTINGS) {
                crate::engine::write_app_log(
                    "app",
                    &format!("The settings couldn't be saved, so DirectX may be tried first again: {error}"),
                );
            }
        }
    }

    /// The window's last size, kept within reason as the file can be edited by hand, if it was
    /// maximized, and where it was.
    // Only the Windows desktop reads these at start; the Linux desktop reads no Hub settings.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn last_window() -> Option<([f32; 2], bool, Option<[f32; 2]>)> {
        let config = Self::parse(&path())?;
        let [width, height] = config.window_size.unwrap_or([1280.0, 800.0]);
        Some((
            [width.clamp(1000.0, 7680.0), height.clamp(640.0, 4320.0)],
            config.window_maximized,
            config.window_pos.filter(|[x, y]| x.is_finite() && y.is_finite()),
        ))
    }

    /// Blank settings use the public ARK client; custom details must be a complete set.
    pub fn eos_keys(&self) -> Option<crate::eos::Keys> {
        let keys = crate::eos::Keys {
            client: self.eos_client_id.trim().into(),
            secret: self.eos_client_secret.trim().into(),
            deployment: self.eos_deployment.trim().into(),
        };
        if keys.client.is_empty() && keys.secret.is_empty() && keys.deployment.is_empty() {
            return Some(crate::eos::Keys::default());
        }
        (!keys.client.is_empty() && !keys.secret.is_empty() && !keys.deployment.is_empty()).then_some(keys)
    }

    /// Gives every server its own address name. Says whether any changed, as those must be saved.
    fn fix_endpoints(&mut self) -> bool {
        let mut seen = std::collections::HashSet::new();
        let mut changed = false;
        let servers = self.servers.iter_mut();
        #[cfg(target_os = "linux")]
        let servers = {
            let (bound, free): (Vec<_>, Vec<_>) = servers.partition(|server| {
                !server.foreign_pending.is_empty()
                    || server
                        .kept
                        .iter()
                        .any(|kept| is_bare_linux_secret(&kept.raw) || crate::secure::linux_tagged_text(&kept.raw).is_some())
            });
            bound.into_iter().chain(free)
        };
        for server in servers {
            if server.endpoint.is_empty() || !seen.insert(server.endpoint.clone()) {
                server.endpoint = new_id();
                seen.insert(server.endpoint.clone());
                changed = true;
            }
        }
        changed
    }

    /// The server with this name in its local address. Servers started by an older version use
    /// their position in the list until their next restart.
    pub fn find_endpoint(&self, name: &str) -> Option<usize> {
        self.servers
            .iter()
            .position(|s| s.endpoint == name)
            .or_else(|| name.parse().ok().filter(|index| *index < self.servers.len()))
    }

    /// Timed profiles follow the shared profile they're linked to. A link to one that's gone
    /// becomes a plain profile, keeping its text.
    pub fn sync_shared(&mut self) {
        let Self {
            servers, shared_profiles, ..
        } = self;
        for profile in servers
            .iter_mut()
            .flat_map(|s| s.dynamic_profiles.iter_mut())
            .filter(|p| !p.shared.is_empty())
        {
            match shared_profiles.iter().find(|shared| shared.id == profile.shared) {
                Some(shared) => {
                    profile.ini.clone_from(&shared.ini);
                    profile.tuning.clone_from(&shared.tuning);
                }
                None => profile.shared.clear(),
            }
        }
    }

    /// Where a shared profile is used, as "Profile on Server".
    pub fn shared_uses(&self, id: &str) -> Vec<String> {
        let linked = |s: &'_ Server| {
            s.dynamic_profiles
                .iter()
                .filter(|p| p.shared == id)
                .map(|p| format!("{} on {}", p.name, s.name))
                .collect::<Vec<_>>()
        };
        self.servers.iter().flat_map(linked).collect()
    }

    /// Removes a shared profile. Anything linked to it keeps its rates as its own.
    pub fn remove_shared(&mut self, id: &str) {
        self.shared_profiles.retain(|shared| shared.id != id);
        self.sync_shared();
    }

    /// Loads the settings, and saves at once if servers needed address names, so a name given
    /// to the game now is still the same one next time.
    pub fn load() -> Self {
        #[cfg(target_os = "linux")]
        sweep_stage_leftovers(std::time::Duration::from_secs(600));
        let (target, now) = (path(), chrono::Local::now().naive_local());
        let moved = match crate::engine::recover_folder_move(&target, || Self::parse(&target)) {
            Ok(note) => note,
            Err(problem) => {
                crate::engine::write_app_log("app", &problem);
                // Do not start servers or replace their settings while either install path is uncertain.
                return Self {
                    recovery: Some(problem),
                    no_save: true,
                    ..Self::default()
                };
            }
        };
        Self::loaded(&target, now, moved)
    }

    /// The rest of [`Self::load`], once the install folders are known to be where the settings say.
    fn loaded(target: &Path, now: chrono::NaiveDateTime, moved: Option<String>) -> Self {
        let mut config = Self::opened(target, now);
        config.load_problem = config.load_problem.or(moved);
        // Lost secrets are reported through `fail`, which logs it, once there is an engine.
        if let Some(problem) = config.load_problem.as_ref().filter(|_| !config.lost_secrets) {
            crate::engine::write_app_log("app", problem);
        }
        let mut identities_changed = config.fix_endpoints();
        for server in &mut config.servers {
            identities_changed |= server.fix_live_settings();
        }
        identities_changed |= config.take_queued_passwords();
        identities_changed |= config.countdowns_were_silent;
        identities_changed |= config.refresh_event_dates();
        if identities_changed {
            if let Err(error) = config.save_at(target, MAX_SETTINGS) {
                crate::engine::write_app_log(
                    "app",
                    &format!("The settings couldn't be saved after assigning server and live profile identities: {error}"),
                );
            }
        }
        if let Err(error) = keep_copy(target, now, false) {
            crate::engine::write_app_log("app", &format!("The settings history couldn't keep a copy: {error}"));
        }
        config
    }

    /// A countdown with neither server chat nor broadcast on runs its whole length without a word to players. Chat is
    /// switched on; no countdown at all, and staying quiet on an empty server, are choices of their own and stay.
    pub(crate) fn voice_countdowns(&mut self) -> bool {
        let silent = !self.countdown_chat && !self.countdown_broadcast;
        self.countdown_chat |= silent;
        self.countdowns_were_silent |= silent;
        silent
    }

    /// Moves events that were never edited to the current year's dates, once. Returns whether there is anything to save.
    fn refresh_event_dates(&mut self) -> bool {
        if self.event_dates_year >= events::DATES_YEAR {
            return false;
        }
        self.event_dates_year = events::DATES_YEAR;
        for server in &mut self.servers {
            events::refresh_dates(&mut server.events);
        }
        true
    }

    /// The settings as they are when the app opens, with a copy chosen from the history swapped in first, and
    /// the wipes skipped in earlier ones brought back named in whichever note is kept.
    fn opened(target: &Path, now: chrono::NaiveDateTime) -> Self {
        let due = Self::parse(&target.with_file_name(STAGED_FILE))
            .map(|mut copy| copy.skip_due_wipes())
            .unwrap_or_default();
        let note = Self::take_staged(target, now);
        let mut config = Self::read(target);
        if note.as_deref().is_some_and(|note| note.starts_with(EARLIER_BACK)) {
            config.skipped_wipes.extend(due);
        }
        config.load_problem = config.load_problem.take().or(note);
        let said = config.skipped_note(&config.skipped_wipes);
        if !said.is_empty() {
            config.load_problem.get_or_insert_default().push_str(&said);
        }
        // Saved by `load`.
        config.voice_countdowns();
        config
    }

    /// Names the servers at `skipped`, whose due wipes were moved on.
    fn skipped_note(&self, skipped: &[usize]) -> String {
        let names: Vec<&str> = skipped
            .iter()
            .filter_map(|i| self.servers.get(*i))
            .map(|s| s.name.as_str())
            .collect();
        if names.is_empty() {
            String::new()
        } else {
            format!(
                " The scheduled wipe of {} was due in them, so it was moved to its next date.",
                names.join(" and ")
            )
        }
    }

    /// `Server::skip_due_wipe` for every server, in settings from an earlier time. The places of those moved.
    fn skip_due_wipes(&mut self) -> Vec<usize> {
        let today = chrono::Local::now().date_naive();
        self.servers
            .iter_mut()
            .enumerate()
            .filter_map(|(i, server)| server.skip_due_wipe(today).then_some(i))
            .collect()
    }

    /// `Server::take_queued_passwords` for each server, by its own game's file.
    fn take_queued_passwords(&mut self) -> bool {
        let mut changed = false;
        let dirs: Vec<PathBuf> = self.servers.iter().map(Server::ini_dir).collect();
        for (index, server) in self.servers.iter_mut().enumerate() {
            if server
                .pending_ini
                .iter()
                .any(|[file, section, key, _]| ManagedPassword::for_ini(file, section, key).is_some())
            {
                let written = own_game_text(&server.folder, index, &dirs);
                let (taken, left_out) = server.take_queued_passwords(&written);
                changed |= taken;
                for what in left_out {
                    let note = format!("{what} of {} had a change waiting from an older version of this app. It was left out, as it may have been set again since. Set it on the Overview page if it isn't the one you want.", server.name);
                    add_problem(&mut self.load_problem, note);
                    self.lost_secrets = true;
                }
            }
        }
        changed
    }

    /// The settings for a screenshot or preview run: read as they are and never written. A staged
    /// restore stays waiting, a damaged file isn't set aside and nothing is saved or copied, as a real
    /// copy of the app may be open on the same files.
    pub fn load_preview() -> Self {
        Self::preview_at(&path())
    }

    fn preview_at(target: &Path) -> Self {
        let mut config = Self::parse(target).or_else(|| Self::last_good(target)).unwrap_or_default();
        config.fix_endpoints();
        for server in &mut config.servers {
            server.fix_live_settings();
        }
        config.refresh_event_dates();
        config.load_problem = None;
        config.recovery = None;
        config.no_save = true;
        config
    }

    /// Swaps in a copy chosen from the settings history, keeping what it replaces in that history.
    fn take_staged(target: &Path, now: chrono::NaiveDateTime) -> Option<String> {
        let staged = target.with_file_name(STAGED_FILE);
        let cancelled = target.with_file_name(CANCELLED_FILE);
        let _write = crate::engine::lock(&SETTINGS_WRITES);
        if !staged.is_file() {
            let _ = fs::remove_file(&cancelled);
            return None;
        }
        // The restore was called off, but the file couldn't be deleted then, so it is dropped now and never applied.
        if cancelled.exists() {
            return Some(match fs::remove_file(&staged) {
                Ok(()) => {
                    let _ = fs::remove_file(&cancelled);
                    "A restore of earlier settings was called off, so nothing changed.".into()
                }
                Err(error) => format!(
                    "A restore of earlier settings was called off and won't be applied, but its file couldn't be deleted yet: {error}"
                ),
            });
        }
        crate::secure::take_unreadable();
        let Some(mut copy) = Self::parse(&staged) else {
            if crate::secure::take_unreadable() {
                let (note, kept) = keep_unreadable(&staged, target);
                if kept {
                    let _ = fs::remove_file(&staged);
                }
                return Some(format!("The earlier settings you chose couldn't be applied. {note}"));
            }
            let _ = fs::remove_file(&staged);
            return Some("The earlier settings you chose couldn't be read, so nothing changed.".into());
        };
        let unreadable = crate::secure::take_unreadable();
        let skipped = copy.skip_due_wipes();
        // A restore must never grant access from an old copy. If the policy is lost, start closed.
        // Hydrate sealed values before comparing grants. An unreadable old credential
        // must not look like an intentionally cleared one, even for a byte-for-byte restore.
        if unreadable {
            copy.refill_lost(&staged);
        } else {
            copy.keep_stand_ins(&staged);
        }
        let mut current = Self::parse(target);
        let has_current = current.is_some();
        if crate::secure::take_unreadable() {
            if let Some(config) = current.as_mut() {
                config.refill_lost(target);
            }
        }
        let current = current.unwrap_or_else(Self::closed_access);
        let access_changed = copy.keep_access(&current);
        // A build that failed since the copy was made is still one to stay off.
        let held_changed = copy.held_builds != current.held_builds && !unreadable;
        copy.held_builds.clone_from(&current.held_builds);
        // They tell of servers as they were then, and are no reason to refuse a copy that can't be written again.
        let old_marks = !std::mem::take(&mut copy.down_marks).is_empty() && !unreadable;
        if !skipped.is_empty() || access_changed || old_marks || held_changed {
            // Written again without the secrets it can't read, it would lose them.
            if unreadable {
                let (note, kept) = keep_unreadable(&staged, target);
                if kept {
                    let _ = fs::remove_file(&staged);
                }
                let why = if skipped.is_empty() {
                    "because the access settings must be updated and this copy cannot be rewritten here"
                } else {
                    "as a scheduled wipe in them is due and can't be moved"
                };
                return Some(format!("Your earlier settings couldn't be brought back, {why}. {note}"));
            }
            #[cfg(target_os = "linux")]
            copy.fix_endpoints();
            // In the file before it is used, so the wipe isn't due again if the app closes before a save.
            if let Err(error) = settings_bytes(&copy, MAX_SETTINGS).and_then(|bytes| write_staged(&staged, &bytes)) {
                return Some(format!(
                    "Your earlier settings couldn't be brought back, so they'll be tried next time: {error}"
                ));
            }
        }
        // It stays waiting if this fails, as the current settings must never be lost to a restore.
        // Too big to be worth a place in the history, so that one is only moved aside.
        let oversized = fs::metadata(target).is_ok_and(|m| m.len() >= MAX_SETTINGS);
        let kept = if oversized {
            set_aside(target)
        } else if target.is_file() {
            let snapshot = if has_current {
                fs::read(target).and_then(|source| keep_version_snapshot(target, &source))
            } else {
                Ok(())
            };
            snapshot.and_then(|()| keep_copy(target, now, true))
        } else {
            Ok(())
        };
        match kept.and_then(|()| publish_file(&staged, target, true, true)) {
            Ok(()) => Some(EARLIER_BACK.into()),
            // The next time nothing tells that those wipes were due.
            Err(error) => Some(format!(
                "Your earlier settings couldn't be brought back, so they'll be tried next time: {error}{}",
                copy.skipped_note(&skipped)
            )),
        }
    }

    fn closed_access() -> Self {
        Self {
            bot_enabled: false,
            ..Self::default()
        }
    }

    /// Restore data independently of the current listener, credentials and per-server grants.
    fn keep_access(&mut self, now: &Config) -> bool {
        let mut changed = self.web_enabled != now.web_enabled
            || self.web_lan != now.web_lan
            || self.web_port != now.web_port
            || self.web_hosts != now.web_hosts
            || self.web_user != now.web_user
            || self.web_password != now.web_password
            || self.kept[3] != now.kept[3]
            || self.discord_token != now.discord_token
            || self.kept[1] != now.kept[1]
            || self.bot_enabled != now.bot_enabled
            || self.bot_permissions != now.bot_permissions
            || self.bot_guild != now.bot_guild
            || self.api_keys != now.api_keys
            || self.cli_enabled != now.cli_enabled
            || self.cli_allow_risky != now.cli_allow_risky;
        self.web_enabled = now.web_enabled;
        self.web_lan = now.web_lan;
        self.web_port = now.web_port;
        self.web_hosts.clone_from(&now.web_hosts);
        self.web_user.clone_from(&now.web_user);
        self.web_password.clone_from(&now.web_password);
        self.kept[3].clone_from(&now.kept[3]);
        self.discord_token.clone_from(&now.discord_token);
        self.kept[1].clone_from(&now.kept[1]);
        self.bot_enabled = now.bot_enabled;
        self.bot_permissions.clone_from(&now.bot_permissions);
        self.bot_guild.clone_from(&now.bot_guild);
        self.api_keys.clone_from(&now.api_keys);
        self.cli_enabled = now.cli_enabled;
        self.cli_allow_risky = now.cli_allow_risky;
        // A regenerated endpoint must never inherit another server's rights.
        let mut current = BTreeMap::new();
        for server in &now.servers {
            if !server.endpoint.is_empty() {
                current
                    .entry(&server.endpoint)
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some(server));
            }
        }
        let mut seen = std::collections::HashSet::new();
        for server in &self.servers {
            if !seen.insert(&server.endpoint) {
                current.remove(&server.endpoint);
            }
        }
        for server in &mut self.servers {
            let matching = current.get(&server.endpoint).copied().flatten();
            let level = matching.map_or(0, |s| s.tool_access);
            let manage = matching.is_some_and(|s| s.manage_admins);
            let admins = matching.map_or(&[][..], |s| s.admins.as_slice());
            changed |= server.tool_access != level || server.manage_admins != manage || server.admins != admins;
            server.tool_access = level;
            server.manage_admins = manage;
            server.admins = admins.to_vec();
        }
        changed
    }

    /// Earlier copies that can still be read, newest first.
    pub fn settings_history() -> Vec<SavedSettings> {
        let copies = copies_in(&path().with_file_name(COPIES_FOLDER));
        let read = |(path, when): (PathBuf, chrono::NaiveDateTime)| {
            let servers = Self::parse(&path)?.servers.len();
            let size = fs::metadata(&path).map_or(0, |m| m.len());
            Some(SavedSettings { path, when, servers, size })
        };
        copies.into_iter().filter_map(read).collect()
    }

    /// Puts the saved settings into the history now, before something replaces many of them.
    pub fn keep_current_copy() -> io::Result<()> {
        Self::keep_current_copy_at(&path())
    }

    pub(crate) fn keep_current_copy_at(target: &Path) -> io::Result<()> {
        if target.is_file() {
            keep_copy(target, chrono::Local::now().naive_local(), true)
        } else {
            Ok(())
        }
    }

    /// Sets a copy to replace the settings when the app next opens, as servers and jobs rely on the ones in use.
    pub fn restore_settings(copy: &Path) -> io::Result<()> {
        Self::stage_copy(&path(), copy)
    }

    /// Calls off a restore that was set to replace the settings at the next start, as when the restart it needed was cancelled.
    /// Ok(true) when the staged file is gone. Ok(false) when it couldn't be deleted (a program holds it) but a
    /// marker now tells the next start to drop it unapplied. Err when neither worked, so it would still be applied.
    pub fn unstage_restore() -> io::Result<bool> {
        Self::unstage_at(&path())
    }

    fn unstage_at(target: &Path) -> io::Result<bool> {
        let cancelled = target.with_file_name(CANCELLED_FILE);
        match fs::remove_file(target.with_file_name(STAGED_FILE)) {
            Ok(()) => {
                let _ = fs::remove_file(&cancelled);
                Ok(true)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(error) => atomic_write(&cancelled, b"cancelled").map(|()| false).map_err(|_| error),
        }
    }

    /// Only a copy from the settings history can come back.
    fn stage_copy(target: &Path, copy: &Path) -> io::Result<()> {
        let listed = copies_in(&target.with_file_name(COPIES_FOLDER))
            .iter()
            .any(|(found, _)| found == copy);
        if !listed || Self::parse(copy).is_none() {
            return Err(io::Error::other("that copy can't be read"));
        }
        atomic_write(&target.with_file_name(STAGED_FILE), &fs::read(copy)?)?;
        // A called-off restore's marker would have this new one dropped, so it goes, but only once the new file is
        // fully written: if staging fails, the marker still stops the earlier cancelled restore from applying. If it
        // can't be removed the new restore is refused, as the next start would drop it.
        match fs::remove_file(target.with_file_name(CANCELLED_FILE)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    /// The spare from the last save, or else the newest copy in the history that still reads.
    fn last_good(target: &Path) -> Option<Self> {
        Self::last_good_from(target).map(|(config, _, _)| config)
    }

    /// Like `last_good`, with the file it was read from and whether a secret in it couldn't be decrypted.
    fn last_good_from(target: &Path) -> Option<(Self, PathBuf, bool)> {
        let try_file = |file: PathBuf| {
            // Cleared first, as a file that failed to parse part way may have flagged a secret.
            crate::secure::take_unreadable();
            let config = Self::parse(&file)?;
            let unreadable = crate::secure::take_unreadable();
            Some((config, file, unreadable))
        };
        // The history is only listed, which reads a whole folder, once the spare has been found unusable.
        try_file(target.with_extension("bak")).or_else(|| {
            copies_in(&target.with_file_name(COPIES_FOLDER))
                .into_iter()
                .find_map(|(copy, _)| try_file(copy))
        })
    }

    /// A recovered copy is saved over by the next saves, so one holding secrets this user can't decrypt is kept first.
    fn recovered(target: &Path, what: &str) -> Option<Self> {
        let (mut config, source, unreadable) = Self::last_good_from(target)?;
        config.skipped_wipes = config.skip_due_wipes();
        config.load_problem = Some(what.to_string());
        config.after_read(&source, target, unreadable);
        if config.keep_access(&Self::closed_access()) {
            add_problem(
                &mut config.load_problem,
                "Web, Discord, managed administrator and tool access was reset for safety. Review access settings before enabling it again.".into(),
            );
        }
        Some(config)
    }

    fn after_read(&mut self, source: &Path, target: &Path, unreadable: bool) {
        if unreadable {
            self.keep_lost(source, target);
        } else if self.servers.iter().any(|server| !server.from_ini.is_empty()) {
            let lost = self.refill_lost(source);
            if !lost.differs.is_empty() {
                let note = format!("Some passwords need a look.{}", lost.differs_note());
                add_problem(&mut self.load_problem, note);
                self.lost_secrets = true;
            }
        }
    }

    /// For settings parsed from `source` to be saved at once: a password the game's own stands in for stays so, as
    /// after a load (`after_read`), rather than the save making its original the one in use.
    fn keep_stand_ins(&mut self, source: &Path) {
        if self.servers.iter().any(|server| !server.from_ini.is_empty()) {
            self.refill_lost(source);
        }
    }

    /// For settings read from `source` with something in them that couldn't be: keeps that file before any save
    /// blanks it, fills in what the servers' own files still hold, and says so.
    fn keep_lost(&mut self, source: &Path, target: &Path) {
        let lost = self.refill_lost(source);
        // Saves write what is only sealed back as it was, so one copy that holds it all is enough for every later start.
        let copy = if lost.damaged { None } else { self.copy_holding_kept(target) };
        let (mut note, kept) = keep_unreadable(copy.as_deref().unwrap_or(source), target);
        if !lost.app.is_empty() {
            note += &format!(" Not read: {}.", lost.app.join(", "));
        }
        if !lost.servers.is_empty() {
            note += &format!(" Check the passwords and waiting edits of {}.", lost.servers.join(", "));
        }
        if !lost.refilled.is_empty() {
            note += &format!(
                " Taken from GameUserSettings.ini, which may hold an older one: {}.",
                lost.refilled.join(", ")
            );
        }
        note += &lost.differs_note();
        if !lost.dropped.is_empty() {
            note += &format!(" Waiting edits that are dropped: {}.", lost.dropped.join(", "));
        }
        if self.has_unreadable()
            || self
                .servers
                .iter()
                .any(|server| !server.kept.is_empty() || !server.foreign_pending.is_empty())
        {
            note += " What is only sealed is kept as it is and tried again at the next start.";
        }
        if self.servers.iter().any(|server| server.start_hold().is_some()) {
            note += " A server without its password isn't started until it is read again or set, or you choose to start without it, on its Overview page.";
        }
        add_problem(&mut self.load_problem, note);
        self.no_save = !kept;
        self.lost_secrets = true;
    }

    /// The copy kept earlier of a file that held every sealed value that can't be opened now.
    fn copy_holding_kept(&self, target: &Path) -> Option<PathBuf> {
        let servers = self.servers.iter().flat_map(|server| {
            let secrets = server.kept.iter().map(|kept| &kept.raw).filter_map(sealed_text);
            let edits = server
                .foreign_pending
                .iter()
                .filter_map(|row| row.row.as_array()?.last())
                .filter_map(sealed_waiting_text);
            secrets.chain(edits)
        });
        let wanted: Vec<&str> = self.kept_texts().chain(servers).collect();
        let folder = folder_of(target);
        fs::read_dir(folder)
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| is_unreadable_copy(path))
            .find(|path| {
                fs::metadata(path).is_ok_and(|m| m.len() < MAX_SETTINGS)
                    && fs::read_to_string(path).is_ok_and(|text| wanted.iter().all(|value| text.contains(value)))
            })
    }

    /// Non-empty secrets that must be redacted from text returned to tools.
    pub fn secret_values(&self) -> Vec<String> {
        [
            &self.web_password,
            &self.discord_token,
            &self.eos_client_secret,
            &self.curseforge_key,
        ]
        .into_iter()
        .chain(self.api_keys.iter().map(|key| &key.key))
        .chain(self.hooks.iter().map(|hook| &hook.url))
        .chain(self.rcon_profiles.iter().map(|profile| &profile.password))
        .chain(
            self.servers
                .iter()
                .flat_map(|server| [&server.rcon_password, &server.server_password, &server.webhook_url]),
        )
        .filter(|secret| !secret.is_empty())
        .cloned()
        .collect()
    }

    /// The app's own secrets, each beside what was saved for it and couldn't be opened, in the order `keep_app_secrets` reads them.
    fn app_secrets(&mut self) -> Vec<AppSecret<'_>> {
        let [curseforge, discord, eos, web] = &mut self.kept;
        let mut found = vec![
            ("the CurseForge key", &mut self.curseforge_key, curseforge),
            ("the Discord bot's token", &mut self.discord_token, discord),
            ("the Epic client secret", &mut self.eos_client_secret, eos),
            ("the web page's password", &mut self.web_password, web),
        ];
        found.extend(
            self.hooks
                .iter_mut()
                .map(|hook| ("a saved webhook link", &mut hook.url, &mut hook.kept)),
        );
        found.extend(
            self.rcon_profiles
                .iter_mut()
                .map(|profile| ("a saved console password", &mut profile.password, &mut profile.kept)),
        );
        found.extend(self.api_keys.iter_mut().map(|key| ("a web page key", &mut key.key, &mut key.kept)));
        found
    }

    fn kept_texts(&self) -> impl Iterator<Item = &str> {
        let rows = self
            .hooks
            .iter()
            .map(|hook| &hook.kept)
            .chain(self.rcon_profiles.iter().map(|profile| &profile.kept))
            .chain(self.api_keys.iter().map(|key| &key.kept));
        self.kept.iter().chain(rows).map(String::as_str).filter(|text| !text.is_empty())
    }

    /// Whether the app's own secrets or a server's webhook link couldn't be read, and are kept.
    pub(crate) fn has_unreadable(&self) -> bool {
        self.kept_texts().next().is_some()
            || self
                .servers
                .iter()
                .flat_map(|server| &server.kept)
                .any(|kept| kept.field == "webhook_url")
    }

    /// Lets go of those for good. The servers' passwords have their own way, on the Overview page.
    pub(crate) fn forget_unreadable(&mut self) {
        self.app_secrets().into_iter().for_each(|(_, _, kept)| kept.clear());
        self.servers
            .iter_mut()
            .for_each(|server| server.kept.retain(|kept| kept.field != "webhook_url"));
    }

    /// Lets go of what couldn't be read and has been set again since. A server's password it isn't started without
    /// stays until it starts, so one typed and taken out again doesn't start it open.
    pub(crate) fn forget_replaced(&mut self) {
        self.app_secrets()
            .into_iter()
            .filter(|(_, secret, _)| !secret.is_empty())
            .for_each(|(_, _, kept)| kept.clear());
        for server in &mut self.servers {
            for kept in std::mem::take(&mut server.kept) {
                if kept.hold().is_some() || server.still_kept(&kept) {
                    server.kept.push(kept);
                }
            }
            server.from_ini.retain(|field| server.kept.iter().any(|kept| kept.field == field));
        }
    }

    /// These settings as they are saved: what couldn't be opened is put back as it was read, and a server held for
    /// what is gone is marked so that no older version starts it.
    fn with_kept(&self) -> std::borrow::Cow<'_, Self> {
        if self.kept_texts().next().is_none()
            && self.servers.iter().all(|server| {
                server.kept.is_empty()
                    && server.from_ini.is_empty()
                    && server.missing_secrets.is_empty()
                    && server.foreign_pending.is_empty()
            })
        {
            return std::borrow::Cow::Borrowed(self);
        }
        let mut saved = self.clone();
        for (_, secret, kept) in saved
            .app_secrets()
            .into_iter()
            .filter(|(_, secret, kept)| secret.is_empty() && !kept.is_empty())
        {
            *secret = crate::secure::keep(&serde_json::Value::String(std::mem::take(kept)));
        }
        for server in &mut saved.servers {
            let (files, ini) = (server.pending_files.len(), server.pending_ini.len());
            for row in server.foreign_pending.iter().rev() {
                #[cfg(target_os = "linux")]
                if let Some(what) = row.hold().filter(|what| server.queued_only_holds.contains(what)) {
                    server.missing_secrets.retain(|missing| missing != &what);
                }
                let value = crate::secure::keep(&row.row);
                if row.is_entry() {
                    server
                        .pending_ini
                        .insert(row.readable_before.min(ini), [String::new(), String::new(), String::new(), value]);
                } else {
                    server.pending_files.insert(row.readable_before.min(files), [String::new(), value]);
                }
            }
            if !server.missing_secrets.is_empty() && server.start_hold().is_some() {
                server
                    .pending_ini
                    .push([String::new(), String::new(), String::new(), crate::secure::keep(&hold_mark())]);
            }
            server.from_ini.clear();
            for kept in std::mem::take(&mut server.kept) {
                if !server.still_kept(&kept) {
                    continue;
                }
                *server.secret(kept.field) = crate::secure::keep(&kept.raw);
                if kept.stand_in.is_some() {
                    server.from_ini.push(kept.field.to_string());
                }
            }
        }
        std::borrow::Cow::Owned(saved)
    }

    /// Keeps what couldn't be read in `source` and is only sealed, to be written back as it was. A server's password
    /// is taken from the settings file its own game uses meanwhile, so it can start and the start doesn't write a blank
    /// one over it; without one there, its starts are held.
    fn refill_lost(&mut self, source: &Path) -> Lost {
        let saved = read_settings_text(source, None)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
        let mut lost = Lost {
            damaged: saved.is_none(),
            ..Lost::default()
        };
        self.keep_app_secrets(saved.as_ref().unwrap_or(&serde_json::Value::Null), &mut lost);
        // Gone since it was parsed: then any blank password may be a lost one.
        let rows = saved
            .as_ref()
            .and_then(|doc| doc.get("servers")?.as_array())
            .cloned()
            .unwrap_or_else(|| vec![serde_json::json!({"rcon_password": null, "server_password": null}); self.servers.len()]);
        let folders: Vec<PathBuf> = self.servers.iter().map(Server::ini_dir).collect();
        let mut remaining = MAX_SETTINGS;
        for (index, (server, row)) in self.servers.iter_mut().zip(&rows).enumerate() {
            let name = if server.name.trim().is_empty() {
                server.folder.clone()
            } else {
                server.name.clone()
            };
            let raw = |field: &str| row.get(field).filter(|value| value.as_str() != Some(""));
            let game = std::cell::LazyCell::new(|| own_game_text(&server.folder, index, &folders));
            let in_game = |key: &str| game_password(&game, key);
            let refilled = lost.refilled.len();
            let (mut kept, mut missing, mut filled) = (Vec::new(), Vec::new(), Vec::new());
            for ((field, what, key), current) in PASSWORDS.into_iter().zip([&server.rcon_password, &server.server_password]) {
                let stood_in = server.from_ini.iter().any(|from| from == field);
                // One typed into the file since isn't the original that was waited for.
                let Some(raw) = raw(field).filter(|raw| current.is_empty() || (stood_in && is_sealed(raw))) else {
                    continue;
                };
                let (sealed, own) = (is_sealed(raw), in_game(key).filter(|own| own != current));
                let named = format!("{} of {name}", what.trim_start_matches("The "));
                lost.damaged |= !sealed;
                if current.is_empty() && own.is_some() {
                    lost.refilled.push(named);
                } else if own.is_some() {
                    lost.differs.push(named);
                }
                if sealed && (current.is_empty() || own.is_some()) {
                    kept.push(KeptSecret {
                        field,
                        raw: raw.clone(),
                        stand_in: own.clone(),
                    });
                } else if current.is_empty() && own.is_none() {
                    missing.push(what.to_string());
                }
                filled.extend(own.map(|own| (field, own)));
            }
            if let Some(raw) = raw("webhook_url").filter(|_| server.webhook_url.is_empty()) {
                if is_sealed(raw) {
                    kept.push(KeptSecret {
                        field: "webhook_url",
                        raw: raw.clone(),
                        stand_in: None,
                    });
                } else {
                    lost.damaged = true;
                }
            }
            let (mut edits, waiting) = reopen_waiting(row, &server.endpoint, &mut remaining);
            let dropped = !waiting.is_empty();
            lost.damaged |= dropped;
            let dropped_keys = waiting.into_iter().filter_map(|(what, key)| {
                lost.dropped.push(format!("{what} of {name}"));
                key
            });
            let hold_for = |key: &str| {
                let what = waiting_password(key)?;
                let set = |field: &str, current: &str| !current.is_empty() || filled.iter().any(|(at, _)| *at == field);
                match what.as_str() {
                    ADMIN_PASSWORD if set("rcon_password", &server.rcon_password) => None,
                    JOIN_PASSWORD if set("server_password", &server.server_password) => None,
                    ADMIN_PASSWORD | JOIN_PASSWORD => Some(what),
                    _ if in_game(key.trim()).is_some() => None,
                    _ => Some(what),
                }
            };
            missing.extend(dropped_keys.filter_map(|key| hold_for(&key)));
            for row in &mut edits.foreign {
                row.holds_start = row.key().and_then(hold_for).is_some();
            }
            drop(game);
            server.from_ini = kept
                .iter()
                .filter(|kept| kept.stand_in.is_some())
                .map(|kept| kept.field.to_string())
                .collect();
            for (field, own) in filled {
                *server.secret(field) = own;
            }
            if !kept.is_empty() || !missing.is_empty() || dropped || !edits.foreign.is_empty() || lost.refilled.len() > refilled {
                lost.servers.push(name);
            }
            server.kept = kept;
            for what in missing {
                #[cfg(target_os = "linux")]
                server.queued_only_holds.remove(&what);
                if !server.missing_secrets.contains(&what) {
                    server.missing_secrets.push(what);
                }
            }
            if saved.is_some() {
                for what in edits.foreign.iter().filter_map(ForeignWaiting::hold) {
                    server.remember_waiting_hold(what);
                }
                // As they open now: one that failed a moment ago must not be missed by both looks.
                (server.pending_files, server.pending_ini, server.foreign_pending) = (edits.files, edits.ini, edits.foreign);
                // A sealed file that could not be opened is held separately. Do not
                // leave a guard for a draft that cannot be applied or discarded.
                server
                    .ini_guards
                    .retain(|file, _| server.pending_files.iter().any(|row| &row[0] == file));
            }
        }
        lost
    }

    /// Keeps the app's own secrets in `saved` that couldn't be read and are only sealed.
    fn keep_app_secrets(&mut self, saved: &serde_json::Value, lost: &mut Lost) {
        let text =
            |value: &serde_json::Value, field: &str| value.get(field).and_then(serde_json::Value::as_str).unwrap_or_default().to_string();
        let singles = ["curseforge_key", "discord_token", "eos_client_secret", "web_password"]
            .into_iter()
            .map(|field| text(saved, field));
        let rows = [("hooks", "url"), ("rcon_profiles", "password"), ("api_keys", "key")]
            .into_iter()
            .flat_map(|(field, secret)| {
                saved
                    .get(field)
                    .and_then(serde_json::Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(move |row| text(row, secret))
            });
        for ((what, secret, kept), held) in self.app_secrets().into_iter().zip(singles.chain(rows)) {
            if held.is_empty() || !secret.is_empty() {
                continue;
            }
            lost.app.push(what.to_string());
            if crate::secure::is_sealed(&held) {
                *kept = held;
            } else {
                lost.damaged = true;
            }
        }
        lost.app.dedup();
    }

    /// Whether the settings file can be used now, for the recovery screen's retry.
    pub fn readable() -> bool {
        Self::parse(&path()).is_some()
    }

    /// Whether the settings file is too big to load by itself, for the recovery screen.
    pub fn oversized() -> bool {
        fs::metadata(path()).is_ok_and(|m| m.len() >= MAX_SETTINGS)
    }

    /// Loads an oversized file anyway and saves only what's needed from it, without resetting anything.
    pub fn clean_settings() -> io::Result<()> {
        let target = path();
        crate::engine::require_no_folder_move(&target)?;
        Self::clean_at(&target)
    }

    fn clean_at(target: &Path) -> io::Result<()> {
        let _write = crate::engine::lock(&SETTINGS_WRITES);
        crate::secure::take_unreadable();
        let mut config = Self::parse_any_size(target)?;
        if crate::secure::take_unreadable() {
            // Set-aside files are pruned in time, and this one is all that holds those secrets.
            let (note, kept) = keep_unreadable(target, target);
            if !kept {
                return Err(io::Error::other(note));
            }
            config.refill_lost(target);
        } else {
            config.keep_stand_ins(target);
        }
        #[cfg(target_os = "linux")]
        config.fix_endpoints();
        let text = settings_bytes(&config, MAX_SETTINGS)?;
        keep_version_snapshot(target, &fs::read(target)?)?;
        set_aside(target)?;
        atomic_write(target, &text)
    }

    /// Where the settings live.
    pub fn folder() -> PathBuf {
        app_folder("APPDATA")
    }

    /// Sets the unusable file aside and begins again from defaults.
    pub fn start_fresh() -> io::Result<()> {
        let target = path();
        crate::engine::require_no_folder_move(&target)?;
        Self::start_fresh_at(&target)
    }

    /// Writes the defaults out, as a missing file would bring the last good copy back on the next open.
    fn start_fresh_at(target: &Path) -> io::Result<()> {
        let _write = crate::engine::lock(&SETTINGS_WRITES);
        let bytes = settings_bytes(&Self::fresh(), MAX_SETTINGS)?;
        if target.exists() {
            let readable = Self::parse(target).is_some();
            crate::secure::take_unreadable();
            if readable {
                keep_version_snapshot(target, &fs::read(target)?)?;
            }
            set_aside(target)?;
        }
        atomic_write(target, &bytes)
    }

    // Set the feed only on first run. A saved blank project or a missing field in
    // older settings must never silently opt someone back into network requests.
    fn fresh() -> Self {
        if cfg!(feature = "desktop") {
            Self {
                update_project: UPDATE_PROJECT.into(),
                hide_public_ip: true,
                update_test_releases: !env!("CARGO_PKG_VERSION_PRE").is_empty(),
                ..Self::default()
            }
        } else {
            Self::default()
        }
    }

    /// A damaged or lost file is never replaced by a blank one while a good copy exists. A file
    /// that may be fine but can't be opened, or one with no copy to replace it, stays as it is
    /// until a choice is made on the recovery screen.
    fn read(target: &Path) -> Self {
        match fs::metadata(target) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if let Some(config) = Self::recovered(target, "Your settings file was missing, so the last good copy was loaded.") {
                    return config;
                }
                // Copies mean there were settings here, so blank ones don't take over without asking.
                if copies_in(&target.with_file_name(COPIES_FOLDER)).is_empty() {
                    return Self::fresh();
                }
                return Self {
                    recovery: Some("Your settings file is missing, and the earlier copies couldn't be read.".into()),
                    no_save: true,
                    ..Self::default()
                };
            }
            _ => {}
        }
        // Only this file is checked: older copies being tried below are never saved over.
        crate::secure::take_unreadable();
        if let Some(mut config) = Self::parse(target) {
            let unreadable = crate::secure::take_unreadable();
            config.after_read(target, target, unreadable);
            return config;
        }
        if crate::secure::take_unreadable() {
            // Damaged elsewhere as well: kept, and no other copy is loaded without asking.
            let (note, _) = keep_unreadable(target, target);
            return Self {
                recovery: Some(note),
                no_save: true,
                ..Self::default()
            };
        }
        let size = fs::metadata(target).map_or(0, |m| m.len());
        let problem = if size >= MAX_SETTINGS {
            format!(
                "Your settings file is unusually large ({}), so it wasn't loaded.",
                crate::process::format_bytes(size)
            )
        } else if read_settings_text(target, Some(MAX_SETTINGS)).is_err() {
            "Your settings file couldn't be opened. Another program may be using it, or Windows may be blocking it.".to_string()
        } else if let Some(config) = Self::recovered(target, "Your settings file was damaged, so the last good copy was loaded.")
            .filter(|_| set_aside(target).is_ok())
        {
            return config;
        } else {
            "Your settings file is damaged, and it couldn't be replaced with an earlier copy.".to_string()
        };
        Self {
            recovery: Some(problem),
            no_save: true,
            ..Self::default()
        }
    }

    /// Saves the settings, keeping the previous file as a spare.
    pub fn save(&self) -> io::Result<SaveOutcome> {
        self.save_at(&path(), MAX_SETTINGS)
    }

    #[cfg(test)]
    pub(crate) fn read_for_test(target: &Path) -> Self {
        Self::read(target)
    }

    #[cfg(test)]
    pub(crate) fn save_for_test(&self, target: &Path) -> io::Result<SaveOutcome> {
        self.save_at(target, MAX_SETTINGS)
    }

    fn save_at(&self, target: &Path, limit: u64) -> io::Result<SaveOutcome> {
        let fingerprint = |bytes: &[u8]| {
            let mut hasher = std::hash::DefaultHasher::new();
            std::hash::Hasher::write(&mut hasher, bytes);
            std::hash::Hasher::finish(&hasher)
        };
        if self.no_save {
            return Ok(SaveOutcome::Disabled);
        }
        // Check the exact encrypted JSON size before touching the primary, spare or history.
        let bytes = settings_bytes(self, limit)?;
        if let Some(dir) = target.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut saved = crate::engine::lock(&SETTINGS_WRITES);
        let previous = match fs::read(target) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        if let Some(old) = previous {
            // What this run saved itself is protected already, so it isn't parsed again on every save.
            let spare = if saved.get(target) == Some(&fingerprint(&old)) {
                Ok(old)
            } else {
                keep_version_snapshot(target, &old)?;
                protect_snapshot(old)
            };
            // Only the ordinary spare and history can fail without blocking the save.
            if let Err(error) = spare.and_then(|bytes| atomic_write(&target.with_extension("bak"), &bytes)) {
                crate::engine::write_app_log(
                    "app",
                    &format!("The spare copy of the settings (config.bak) couldn't be written: {error}"),
                );
            }
            if let Err(error) = keep_copy(target, chrono::Local::now().naive_local(), false) {
                crate::engine::write_app_log("app", &format!("The settings history couldn't keep a copy: {error}"));
            }
        }
        atomic_write(target, &bytes)?;
        saved.insert(target.to_path_buf(), fingerprint(&bytes));
        Ok(SaveOutcome::Persisted)
    }

    /// Server indexes in the order they're shown. Only the display order changes: running jobs
    /// and the addresses given to the game rely on each server keeping its index.
    pub fn tab_order(&self) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.servers.len()).collect();
        order.sort_by_cached_key(|i| (self.servers[*i].tab_order, self.servers[*i].folder.to_lowercase()));
        order
    }

    fn set_tab_order(&mut self, order: &[usize]) {
        for (position, index) in order.iter().enumerate() {
            if let Some(server) = self.servers.get_mut(*index) {
                server.tab_order = position as i32;
            }
        }
    }

    /// Moves one server to a new position in the list.
    pub fn move_tab(&mut self, index: usize, position: usize) {
        let mut order = self.tab_order();
        order.retain(|i| *i != index);
        order.insert(position.min(order.len()), index);
        self.set_tab_order(&order);
    }

    pub fn sort_tabs_by_name(&mut self) {
        let mut order = self.tab_order();
        order.sort_by_cached_key(|i| self.servers[*i].name.to_lowercase());
        self.set_tab_order(&order);
    }

    /// The default install location, or the app's own data folder.
    pub fn default_servers_folder(&self) -> PathBuf {
        if self.servers_folder.trim().is_empty() {
            data_dir().join("Servers")
        } else {
            PathBuf::from(&self.servers_folder)
        }
    }

    /// Where one shared copy of the server is downloaded before going to each server.
    pub fn update_cache(&self) -> PathBuf {
        let parent = self.update_cache_parent.trim();
        if parent.is_empty() {
            self.default_servers_folder().join("UpdateCache")
        } else {
            Path::new(parent).join("UpdateCache")
        }
    }

    pub fn default_cluster_storage(&self) -> Option<PathBuf> {
        let base = self.default_cluster_dir.trim();
        (!base.is_empty()).then(|| Path::new(base).join("clusters"))
    }

    pub fn inherit_storage(&mut self) {
        for server in &mut self.servers {
            server.inherited_cluster_dir.clone_from(&self.default_cluster_dir);
        }
    }

    /// Where updates download to first. Without this, each server updates straight from Steam
    /// and Smart Copy has nothing to do.
    pub fn shared_download(&self) -> Option<PathBuf> {
        (self.shared_cache && !self.server_in_update_cache()).then(|| self.update_cache())
    }

    /// A server installed there would be copied onto itself, and lost when the download is cleared,
    /// as would backups or cluster data kept there.
    pub fn server_in_update_cache(&self) -> bool {
        self.server_data_in(&self.update_cache())
    }

    /// Whether a server's install, backups or cluster data sit in `folder`, so deleting it would lose them.
    pub fn server_data_in(&self, folder: &Path) -> bool {
        if self
            .default_cluster_storage()
            .is_some_and(|path| crate::engine::contains_folder(folder, &path))
        {
            return true;
        }
        let inside = |path: &str| !path.trim().is_empty() && crate::engine::contains_folder(folder, path.as_ref());
        self.servers
            .iter()
            .any(|s| inside(&s.folder) || inside(&s.backup_dir) || inside(&s.cluster_dir))
    }

    /// The first free game and RCON ports, so new servers never clash with existing ones.
    pub fn free_ports(&self) -> (u16, u16) {
        free_ports_in(&self.taken_ports(&[]))
    }

    /// The first data port from the game's own default, 27015, that no server's game or data port
    /// (both UDP) uses, and that isn't one of `avoid`, each as (is TCP, port).
    pub fn free_udp_port(&self, avoid: &[(bool, u16)]) -> u16 {
        free_udp_in(&self.taken_ports(avoid), &[])
    }

    /// Every port a server uses, the web page's and the live settings page's (both TCP), and `besides`,
    /// each as (is TCP, port). Worked out once per search, as each server's ports come from its whole
    /// launch line.
    fn taken_ports(&self, besides: &[(bool, u16)]) -> std::collections::HashSet<(bool, u16)> {
        self.taken_ports_where(|_, _| true, None, besides)
    }

    /// As `taken_ports`, counting only the servers `keep` picks by their place and what they're launched
    /// with. The app's own pages count whether open or not, as either can be switched on, and with an
    /// `address` only those listening where a console on it would land (`checks::app_listener`).
    fn taken_ports_where(
        &self,
        keep: impl Fn(usize, &crate::launch::Effective) -> bool,
        address: Option<&str>,
        besides: &[(bool, u16)],
    ) -> std::collections::HashSet<(bool, u16)> {
        use crate::checks::{same_address, Page};
        let launched = self
            .servers
            .iter()
            .enumerate()
            .map(|(i, s)| (i, crate::launch::effective(s)))
            .filter(|(i, l)| keep(*i, l));
        let pages = Page::ALL
            .into_iter()
            .map(|page| page.listens(self))
            .filter(|(_, at)| address.is_none_or(|address| same_address(address, at)));
        launched
            .flat_map(|(_, l)| crate::checks::effective_ports(&l))
            .chain(pages.map(|(port, _)| (true, port)))
            .chain(besides.iter().copied())
            .collect()
    }

    /// True when a server here uses `port` over TCP, as its console port: the web and live settings
    /// pages are TCP too, so a game or data port (UDP) with the same number doesn't stop them.
    pub fn server_uses_port(&self, port: u16) -> bool {
        self.servers.iter().any(|s| crate::checks::ports(s).contains(&(true, port)))
    }

    /// Keeps an imported server's game, console and data ports only where no other server uses them
    /// with the same protocol on an overlapping address; anything else gets a free port. The game port
    /// moves only when another such server's game or data port (UDP) is that exact port, and the console
    /// port only when another such server's console port or the app's web or live settings page (TCP)
    /// uses it. Servers on separate addresses (-MultiHome) can share ports, as `checks::clash` allows.
    pub fn settle_ports(&self, server: &mut Server) -> Vec<String> {
        let address = crate::launch::effective(server).multihome;
        let used = self.taken_ports_where(
            |_, other| crate::checks::same_address(&address, &other.multihome),
            Some(&address),
            &[],
        );
        let before = [
            ("game", Some(server.port)),
            ("console", Some(server.rcon_port)),
            ("data", server.udp_port),
        ];
        if used.contains(&(false, server.port)) {
            server.port = free_ports_in(&used).0;
        }
        if used.contains(&(true, server.rcon_port)) {
            server.rcon_port = free_ports_in(&used).1;
        }
        // The console port is TCP, so a data port (UDP) that has its number is kept.
        if server
            .udp_port
            .is_some_and(|udp| used.contains(&(false, udp)) || udp == server.port)
        {
            server.udp_port = Some(free_udp_in(&used, &[server.port, server.rcon_port]));
        }
        let of_a_server = |port: (bool, u16)| {
            self.servers.iter().any(|s| {
                let line = crate::launch::effective(s);
                crate::checks::same_address(&address, &line.multihome) && crate::checks::effective_ports(&line).contains(&port)
            })
        };
        before
            .into_iter()
            .zip([Some(server.port), Some(server.rcon_port), server.udp_port])
            .filter_map(|((what, was), now)| {
                let (was, now) = was.zip(now).filter(|(was, now)| was != now)?;
                let who = if of_a_server((what == "console", was)) {
                    "Another server"
                } else if what == "data" {
                    "Its game port"
                } else {
                    "This app's web or live settings page"
                };
                Some(format!("{who} already uses {what} port {was}, so {} gets {now}.", server.name))
            })
            .collect()
    }

    /// Ports for a copy of a server, so the two never clash, also leaving out `busy`: the ports running servers were started on, which an
    /// edit to their settings since doesn't free until they restart.
    pub fn copy_ports_besides(&self, with_udp: bool, busy: &[(bool, u16)]) -> (u16, u16, Option<u16>) {
        fresh_ports(&self.taken_ports(busy), with_udp)
    }

    /// Ports for the server at `index`, as Fix ports gives it. One that clashes with another server's, with
    /// this app's own pages or with `busy` (the ports running servers were started on) is replaced by one
    /// clear of them all. The rest stay, as router forwards and saved joins name them. A data port only when
    /// it has one now. One another program on this PC holds is replaced too, but not what the server runs on itself
    /// (`own`).
    pub fn new_ports_for(&self, index: usize, busy: &[(bool, u16)], own: &[(bool, u16)]) -> (u16, u16, Option<u16>) {
        let busy: Vec<(bool, u16)> = busy.iter().copied().filter(|port| !own.contains(port)).collect();
        let used = self.taken_ports_where(|i, _| i != index, None, &busy);
        let Some(server) = self.servers.get(index) else {
            return fresh_ports(&used, false);
        };
        // Servers on separate addresses can share ports, so only those on an overlapping one clash.
        let address = crate::launch::effective(server).multihome;
        let clashing = self.taken_ports_where(
            |i, other| i != index && crate::checks::same_address(&address, &other.multihome),
            Some(&address),
            &busy,
        );
        let taken = |tcp: bool, port: u16| clashing.contains(&(tcp, port)) || (!own.contains(&(tcp, port)) && held_on_pc(tcp, port));
        let game = if taken(false, server.port) {
            free_ports_in(&used).0
        } else {
            server.port
        };
        let rcon = if taken(true, server.rcon_port) {
            free_ports_in(&used).1
        } else {
            server.rcon_port
        };
        let udp = server.udp_port.map(|udp| {
            if udp == game || taken(false, udp) {
                free_udp_in(&used, &[game, rcon])
            } else {
                udp
            }
        });
        (game, rcon, udp)
    }
}

/// The first free game and console ports in `used`, and a data port when asked for one.
fn fresh_ports(used: &std::collections::HashSet<(bool, u16)>, with_udp: bool) -> (u16, u16, Option<u16>) {
    let (game, rcon) = free_ports_in(used);
    (game, rcon, with_udp.then(|| free_udp_in(used, &[game, rcon])))
}

/// The first game port (UDP) and console port (TCP) not in `used`, as (is TCP, port). An ASA server
/// binds only its own game port, so the next one up can be another server's.
fn free_ports_in(used: &std::collections::HashSet<(bool, u16)>) -> (u16, u16) {
    let game = (7777..=u16::MAX)
        .find(|port| !used.contains(&(false, *port)) && !held_on_pc(false, *port))
        .unwrap_or(7777);
    let rcon = (27020..=u16::MAX)
        .find(|port| !used.contains(&(true, *port)) && !held_on_pc(true, *port))
        .unwrap_or(27020);
    (game, rcon)
}

/// Whether another program on this PC holds the port now. Only user actions ask, never a frame.
fn held_on_pc(tcp: bool, port: u16) -> bool {
    #[cfg(test)]
    return tests::PORTS_HELD.with(|held| held.borrow().contains(&(tcp, port)));
    #[cfg(not(test))]
    matches!(crate::net::in_use("", tcp, port), Ok(true))
}

/// The first data port from 27015 that no UDP port in `used` takes, and that isn't one of `own`.
fn free_udp_in(used: &std::collections::HashSet<(bool, u16)>, own: &[u16]) -> u16 {
    (27015..=u16::MAX)
        .find(|port| !used.contains(&(false, *port)) && !own.contains(port) && !held_on_pc(false, *port))
        .unwrap_or(27015)
}

/// The name of a copy: "Name copy", then "Name copy 2" and so on.
pub fn copy_name(name: &str, number: u32) -> String {
    if number == 1 {
        format!("{name} copy")
    } else {
        format!("{name} copy {number}")
    }
}

/// The first copy name that `taken` doesn't hold, ignoring case.
pub fn unused_copy(name: &str, taken: &[String]) -> String {
    (1..)
        .map(|n| copy_name(name, n))
        .find(|c| !taken.iter().any(|t| t.eq_ignore_ascii_case(c)))
        .unwrap_or_default()
}

/// The first numbered copy of `folder` that is neither one of the `configured` folders nor already on disk.
/// A trailing slash is dropped first, as "C:\Servers\A\ copy" would sit inside the server's own folder, and
/// slashes and case don't make a folder look different. One shared check for every way of copying a server.
/// A drive's root has nothing to add "copy" to ("C:\" without its slash is the drive-relative "C:"), so the copy
/// of a server installed there is named after a folder in it instead.
/// None when there is no sensible sibling: a drive's root, where any copy would sit inside the source, or when
/// the first `COPY_PROBES` names are all taken, so a slow share is never asked about more than that many.
pub fn free_copy(folder: &str, configured: &[String]) -> Option<String> {
    const COPY_PROBES: u32 = 50;
    let tidy = |path: &str| path.trim().trim_end_matches(['\\', '/']).replace('/', "\\").to_lowercase();
    let taken: Vec<String> = configured.iter().map(|path| tidy(path)).collect();
    let trimmed = folder.trim().trim_end_matches(['\\', '/']);
    // "C:\" without its slash is the drive-relative "C:", and a copy named after it would be a child of the source.
    // Nor has a share's root: "\\nas\ark copy" would be another share.
    if trimmed.is_empty() || trimmed.ends_with(':') || Path::new(trimmed).file_name().is_none() {
        return None;
    }
    let source = tidy(trimmed);
    (1..=COPY_PROBES)
        .map(|n| copy_name(trimmed, n))
        .filter(|candidate| !tidy(candidate).starts_with(&format!("{source}\\")))
        .find(|candidate| !taken.contains(&tidy(candidate)) && !Path::new(candidate).exists())
}

/// A random name for something that needs to keep its identity.
pub fn new_id() -> String {
    crate::secure::to_hex(&crate::secure::random_bytes(8))
}

/// A random password from the system's secure random source.
pub fn random_password() -> String {
    const LETTERS: &[u8] = b"abcdefghjkmnpqrstuvwxyzABCDEFGHJKMNPQRSTUVWXYZ23456789";
    crate::secure::random_bytes(16)
        .iter()
        .map(|b| LETTERS[*b as usize % LETTERS.len()] as char)
        .collect()
}

#[cfg(test)]
mod secret_envelope_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn arkasm_network_backup_destination_survives_preview_adoption_and_reload() {
        use crate::engine::{Engine, ManagerImport};
        let root = crate::paths::TestDir::new("arkasm-net");
        let servers = root.join("servers");
        let home = servers.join("Ragnarok");
        fs::create_dir_all(home.join("Files")).unwrap();
        let master = root.join("MasterSettings.config");
        fs::write(
            &master,
            serde_json::json!({"AllServersFolder": servers, "ServerFilesFolderName":"Files"}).to_string(),
        )
        .unwrap();
        let raw = r"\\backup.invalid\Ark Backups\Cluster One";
        let expected = Path::new(raw).join("Ragnarok_WP");
        let data = serde_json::json!({"OverrideDefaultBackupsLocation":true, "AltSaveDirectoryName":raw, "ServerMap":"Ragnarok_WP"});
        fs::write(home.join("Settings.config"), data.to_string()).unwrap();
        let target = root.join("hub/config.json");
        let engine = Engine::new(Config::default(), false);
        engine.use_test_settings_target(&target);
        let request = ManagerImport::ArkAsm {
            path: Some(master.clone()),
            servers: true,
        };
        let preview = engine.preview_manager_import(&request).unwrap();
        assert!(preview.custom_backups, "{:?}", preview.details);
        assert!(preview.details.iter().any(|d| d.contains(expected.to_str().unwrap())));
        engine.restore_arkasm(&master, true, false).unwrap();
        let mut config = Config::opened(&target, chrono::Local::now().naive_local());
        assert_eq!(config.servers[0].backup_dir, raw);
        assert_eq!(config.servers[0].backups_dir(), expected);
        // A server adopted by an earlier version may still use local saves.
        config.servers[0].backup_dir.clear();
        let old = Engine::new(config, false);
        let skipped = old.preview_manager_import(&request).unwrap();
        assert!(skipped.servers.is_empty());
        assert!(skipped.details.iter().any(|d| d.contains("base folder") && d.contains(raw)));
        assert!(old.config().servers[0].backup_dir.is_empty());
    }

    #[test]
    fn arkasm_backup_locations_survive_reload_and_receive_real_world_archives() {
        use crate::{backup, engine::Engine};
        let root = crate::paths::TestDir::new("arkasm-backups");
        let master = root.join("MasterSettings.config");
        let target = root.join("hub/config.json");
        let servers = root.join("servers");
        fs::create_dir_all(&servers).unwrap();
        fs::write(
            &master,
            serde_json::json!({"AllServersFolder":servers, "ServerFilesFolderName":"Files"}).to_string(),
        )
        .unwrap();
        let engine = Engine::new(Config::default(), false);
        engine.use_test_settings_target(&target);
        let map = "Ragnarok_WP";
        let old = "Ragnarok_WP_01.11.2026_10.00.00.zip";
        let mut expected = std::collections::HashMap::new();
        for name in ["Base", "Expanded", "Existing", "Default"] {
            let home = servers.join(name);
            let server = Server {
                folder: home.join("Files").display().to_string(),
                map: map.into(),
                ..Default::default()
            };
            fs::create_dir_all(server.saves_dir()).unwrap();
            fs::create_dir_all(server.ini_dir()).unwrap();
            fs::write(server.saves_dir().join("Ragnarok_WP.ark"), b"world").unwrap();
            let base = root.join("Backups with spaces").join(name);
            let destination = if name == "Default" { server.saves_dir() } else { base.join(map) };
            let mut data = serde_json::json!({"ServerMap":map,"OverrideDefaultBackupsLocation":"True"});
            match name {
                "Default" => {
                    data["OverrideDefaultBackupsLocation"] = false.into();
                    data["AltSaveDirectoryName"] = "stale".into();
                }
                "Expanded" => data["AltSavedArksFolder"] = serde_json::json!(destination),
                "Existing" => {
                    fs::create_dir_all(&destination).unwrap();
                    fs::write(destination.join(old), b"keep").unwrap();
                    data["AltSaveDirectoryName"] = serde_json::json!(destination);
                }
                _ => data["AltSaveDirectoryName"] = serde_json::json!(base),
            }
            fs::write(home.join("Settings.config"), data.to_string()).unwrap();
            expected.insert(name, destination);
        }
        let said = engine.restore_arkasm(&master, true, false).unwrap();
        let config = Config::opened(&target, chrono::Local::now().naive_local());
        assert_eq!(config.servers.len(), expected.len(), "{said}");
        let reopened = Engine::new(config, false);
        reopened.use_test_settings_target(&target);
        let profiles = reopened.config().servers.clone();
        for (index, server) in profiles.iter().enumerate() {
            let destination = &expected[server.name.as_str()];
            assert_eq!(&server.backups_dir(), destination);
            assert!(reopened.backup_blocking(index, server, true, false), "{}", server.name);
            let archive = backup::list(destination).into_iter().find(|(p, _)| backup::is_manual(p)).unwrap().0;
            let zip = zip::ZipArchive::new(fs::File::open(archive).unwrap()).unwrap();
            assert!(zip.file_names().any(|n| n.unwrap().ends_with("Ragnarok_WP.ark")));
            if server.name == "Existing" {
                assert_eq!(fs::read(destination.join(old)).unwrap(), b"keep");
                assert!(!destination.join(map).exists());
            }
            if server.name == "Base" {
                drop(zip);
                fs::rename(destination, root.join("disconnected")).unwrap();
                fs::write(destination, b"unavailable").unwrap();
                assert!(!reopened.backup_blocking(index, server, true, false));
                assert!(backup::list(&server.saves_dir()).is_empty());
                assert_eq!(reopened.config().servers[index].backups_dir(), *destination);
            }
        }
    }

    #[test]
    #[ignore = "Requires the three pinned ASA template pairs in ASA_TEMPLATE_DIR"]
    fn external_asa_profiles_survive_adoption_reload_and_startup() {
        use crate::{engine::Engine, ini, launch};
        let fixtures = PathBuf::from(std::env::var_os("ASA_TEMPLATE_DIR").expect("ASA_TEMPLATE_DIR"));
        for case in ["Default", "Syntac", "Manager"] {
            let root = crate::paths::TestDir::new(case);
            let target = root.join("state/config.json");
            let engine = Engine::new(Config::default(), false);
            engine.use_test_settings_target(&target);
            let server = Server {
                name: case.into(),
                folder: root.join("install").display().to_string(),
                ..Default::default()
            };
            fs::create_dir_all(server.server_exe().parent().unwrap()).unwrap();
            fs::write(server.server_exe(), b"").unwrap();
            let dir = server.ini_dir();
            fs::create_dir_all(&dir).unwrap();
            for name in ["Game.ini", "GameUserSettings.ini"] {
                fs::copy(fixtures.join(case).join(name), dir.join(name)).unwrap();
            }
            let (reviewed, digest, _) = engine.review_install(server).unwrap();
            let (job, receipt) = engine.start_install_import_reported(reviewed, Some(digest), None).unwrap();
            job.join().unwrap();
            receipt.try_recv().unwrap();
            let stored = Config::opened(&target, chrono::Local::now().naive_local()).servers.remove(0);
            assert_eq!(stored.rcon_enabled, case == "Manager", "{case}");
            if case == "Syntac" {
                assert_eq!(stored.max_players, 20);
            }
            if case == "Manager" {
                assert_eq!(stored.session_name, "ASADedicatedManager_Server");
            }
            let file = dir.join("GameUserSettings.ini");
            assert_eq!(
                fs::read(&file).unwrap(),
                fs::read(fixtures.join(case).join("GameUserSettings.ini")).unwrap()
            );
            for _ in 0..2 {
                launch::apply_ini(&stored, 0, 8911).unwrap();
                let text = ini::read_text(&file).unwrap();
                assert_eq!(
                    ini::get(&text, "ServerSettings", "RCONEnabled").unwrap().to_lowercase(),
                    stored.rcon_enabled.to_string(),
                    "{case}"
                );
                assert_eq!(
                    fs::read(dir.join("Game.ini")).unwrap(),
                    fs::read(fixtures.join(case).join("Game.ini")).unwrap()
                );
            }
        }
    }

    /// A settings file in a folder of its own.
    pub(super) fn settings_in(name: &str) -> (PathBuf, PathBuf) {
        let dir = crate::paths::scratch(name);
        let target = dir.join("config.json");
        (dir, target)
    }

    #[cfg(windows)]
    fn waiting() -> Server {
        let ini = |file: &str, key: &str| [file.to_string(), "S".to_string(), key.to_string(), "1".to_string()];
        Server {
            pending_ini: vec![ini("Game.ini", "A"), ini("GameUserSettings.ini", "B")],
            pending_files: vec![["Game.ini".into(), "old game".into()]],
            ..Server::default()
        }
    }

    #[cfg(windows)]
    #[test]
    fn edits_set_aside_by_a_restore_come_back_with_undo() {
        let mut server = waiting();
        let before = server.clone();
        let aside = server.take_queued(&["Game.ini"]);
        assert_eq!(server.pending_ini.len(), 1, "the other file's edit stays");
        assert!(server.pending_files.is_empty());
        // Carried through the note a restore leaves for its Undo.
        let note = std::env::temp_dir().join(format!("hub-queue-note-{}.json", std::process::id()));
        aside.store(&note).unwrap();
        let loaded = QueuedEdits::load(&note).unwrap();
        assert_eq!(loaded, aside);
        assert!(
            !std::fs::read_to_string(&note).unwrap().contains("old game"),
            "whole files can hold passwords, so the note is encrypted"
        );
        // Something queued since, for the same file, is newer than the old whole file.
        server.pending_files.push(["Game.ini".into(), "newer game".into()]);
        assert!(!server.put_queued_back(loaded.clone()), "nothing old is left to put back");
        assert_eq!(
            server.pending_files,
            [["Game.ini".to_string(), "newer game".to_string()]],
            "the newer whole file is not replaced"
        );
        assert_eq!(
            server.pending_ini.len(),
            1,
            "an older single edit would land over the newer whole file, so it is left out"
        );
        // With a newer single edit instead, the older ones go in front of it.
        let mut later = waiting();
        later.take_queued(&["Game.ini", "GameUserSettings.ini"]);
        later.pending_ini.push(["Game.ini".into(), "S".into(), "A".into(), "newer".into()]);
        assert!(later.put_queued_back(loaded));
        assert_eq!(later.pending_ini[0][3], "1");
        assert_eq!(later.pending_ini.last().unwrap()[3], "newer");
        // Put back with nothing newer, the queue is as it was.
        let mut again = before.clone();
        let aside = again.take_queued(&["Game.ini", "GameUserSettings.ini"]);
        assert!(again.pending_ini.is_empty() && again.pending_files.is_empty());
        again.put_queued_back(aside);
        assert_eq!((again.pending_ini, again.pending_files), (before.pending_ini, before.pending_files));
        QueuedEdits::default().store(&note).unwrap();
        assert!(!note.exists(), "an empty note is removed");
        assert!(QueuedEdits::load(&note).unwrap().is_empty(), "no note is an empty one");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_linked_settings_history_folder_is_never_followed() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let (dir, target) = settings_in("linked-history");
        let elsewhere = dir.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        let theirs = elsewhere.join("config-20200101-000000.json");
        fs::write(&theirs, "{}").unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir.join(COPIES_FOLDER)).unwrap();
        fs::write(&target, "{}").unwrap();
        let now = chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap().and_hms_opt(0, 0, 0).unwrap();
        assert!(keep_copy(&target, now, true).is_err());
        assert!(keep_version_snapshot(&target, b"{}").is_err());
        assert!(copies_in(&dir.join(COPIES_FOLDER)).is_empty(), "a linked folder lists no copies");
        let names: Vec<_> = fs::read_dir(&elsewhere).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["config-20200101-000000.json"], "nothing written or pruned through the link");

        fs::remove_file(dir.join(COPIES_FOLDER)).unwrap();
        keep_copy(&target, now, true).unwrap();
        keep_version_snapshot(&target, b"{}").unwrap();
        let history = dir.join(COPIES_FOLDER);
        assert_eq!(copies_in(&history).len(), 1);
        assert_eq!(fs::metadata(&history).unwrap().permissions().mode() & 0o777, 0o700);
        for entry in fs::read_dir(&history).unwrap() {
            assert_eq!(entry.unwrap().metadata().unwrap().mode() & 0o777, 0o600);
        }
        assert_eq!(fs::read(history.join(version_snapshot("legacy"))).unwrap(), b"{}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn a_note_that_cant_be_trusted_is_an_error_not_an_empty_queue() {
        let note = std::env::temp_dir().join(format!("hub-queue-bad-note-{}.json", std::process::id()));
        // A file name the queue would write to outside the settings folder.
        let evil = QueuedEdits {
            files: vec![["..\\..\\Evil.bat".into(), "x".into()]],
            ..Default::default()
        };
        std::fs::write(&note, serde_json::to_string(&evil).unwrap()).unwrap();
        assert!(QueuedEdits::load(&note).is_err());
        let sealed = QueuedEdits {
            files: vec![["..\\Evil.ini".into(), "x".into()]],
            ..Default::default()
        };
        std::fs::write(&note, crate::secure::seal(&serde_json::to_string(&sealed).unwrap()).unwrap()).unwrap();
        assert!(QueuedEdits::load(&note).is_err(), "encrypted notes are checked too");
        std::fs::write(&note, "not a note").unwrap();
        assert!(QueuedEdits::load(&note).is_err());
        std::fs::write(&note, "{\"ini\":[").unwrap();
        assert!(QueuedEdits::load(&note).is_err());
        let good = QueuedEdits {
            files: vec![["Game.ini".into(), "x".into()]],
            ..Default::default()
        };
        good.store(&note).unwrap();
        assert_eq!(QueuedEdits::load(&note).unwrap(), good);
        std::fs::remove_file(&note).unwrap();
    }

    #[test]
    fn maps_are_saved_picked_and_forgotten() {
        let mut s = Server {
            custom_map: true,
            map: " Svartalfheim_WP ".into(),
            map_mod: Some(5),
            ..Server::default()
        };
        assert_eq!(s.save_map(), Ok(true));
        assert_eq!(
            s.saved_maps,
            vec![SavedMap {
                name: "Svartalfheim_WP".into(),
                mod_id: Some(5)
            }]
        );
        s.map_mod = Some(6);
        assert_eq!(s.save_map(), Ok(false), "the same name is updated, not repeated");
        assert_eq!(s.saved_maps.len(), 1);
        assert_eq!(s.saved_maps[0].mod_id, Some(6));
        s.map = "Other_WP".into();
        s.map_mod = None;
        s.custom_map = false;
        s.save_map().unwrap();
        assert!(s.pick_map(0));
        assert!(s.custom_map && s.map == "Svartalfheim_WP" && s.map_mod == Some(6));
        assert!(!s.pick_map(9));
        s.saved_maps.push(SavedMap {
            name: "..\\x".into(),
            mod_id: None,
        });
        s.saved_maps.push(SavedMap {
            name: "  ".into(),
            mod_id: None,
        });
        let (before, count) = (s.map.clone(), s.saved_maps.len());
        assert!(
            !s.pick_map(count - 1) && !s.pick_map(count - 2),
            "a hand-edited bad name is never picked"
        );
        assert_eq!(s.map, before);
        s.saved_maps.truncate(count - 2);
        assert!(s.forget_map(0));
        assert!(!s.forget_map(5));
        assert_eq!(s.saved_maps.len(), 1);
        assert_eq!(s.map, "Svartalfheim_WP", "forgetting leaves the map in use alone");
    }

    #[test]
    fn unsafe_names_and_a_full_list_are_refused() {
        let mut s = Server {
            map: "..\\x".into(),
            ..Server::default()
        };
        assert!(s.save_map().is_err());
        s.map = String::new();
        assert!(s.save_map().is_err());
        for i in 0..MAX_SAVED_MAPS {
            s.map = format!("Map{i}_WP");
            s.save_map().unwrap();
        }
        s.map = "One_More_WP".into();
        assert!(s.save_map().is_err());
        s.map = "map0_wp".into();
        assert_eq!(s.save_map(), Ok(false), "an existing name can still be updated when full");
    }

    #[test]
    fn old_files_without_a_list_still_load() {
        let s: Server = serde_json::from_str("{\"map\":\"TheIsland_WP\"}").unwrap();
        assert!(s.saved_maps.is_empty());
    }

    #[test]
    fn a_mod_flag_is_set_only_for_a_mod_still_on_the_list() {
        let mut s = Server {
            mods: vec![1, 2],
            ..Server::default()
        };
        // A tool removed mod 2 while the row was on screen, and then it was clicked.
        s.remove_mod(2);
        Server::set_mod_flag(&s.mods, &mut s.disabled_mods, 2, true);
        assert!(s.disabled_mods.is_empty());
        Server::set_mod_flag(&s.mods, &mut s.disabled_mods, 1, true);
        assert_eq!(s.disabled_mods, [1]);
        Server::set_mod_flag(&s.mods, &mut s.disabled_mods, 1, false);
        assert!(s.disabled_mods.is_empty());
    }

    thread_local! {
        /// Makes keeping a copy of a file with unreadable secrets fail, as a full disk would.
        pub(super) static KEEP_FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// How often `protect_snapshot` parsed a settings file on this thread.
        pub(super) static SNAPSHOTS_PARSED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
        /// The ports (is TCP, port) another program on this PC holds, as far as this thread's tests go.
        pub(super) static PORTS_HELD: std::cell::RefCell<Vec<(bool, u16)>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    impl Config {
        /// Every server's name and the folder its backups land in but `server`'s, for `backup_sharer` to
        /// compare on disk once the settings lock is let go. `server` is found by its id, as a worker asks
        /// a while after it started and a removal meanwhile would put another server at its old place;
        /// `index` is only for one without an id, as in a test.
        pub fn backup_folders(&self, server: &Server, index: usize) -> Vec<(String, PathBuf)> {
            let mine = |i: usize, o: &Server| {
                if server.endpoint.is_empty() {
                    i == index
                } else {
                    o.endpoint == server.endpoint
                }
            };
            self.servers
                .iter()
                .enumerate()
                .filter(|(i, o)| !mine(*i, o))
                .map(|(_, o)| (o.name.clone(), o.backups_dir()))
                .collect()
        }

        /// Ports for a copy of a server, so the two never clash. The data port only when it has one. The
        /// app itself always passes the running servers' ports, by `copy_ports_besides`.
        pub fn copy_ports(&self, with_udp: bool) -> (u16, u16, Option<u16>) {
            self.copy_ports_besides(with_udp, &[])
        }
    }

    #[test]
    fn unkept_unreadable_source_blocks_saves() {
        let (dir, target) = settings_in("data13-nosave");
        let text = r#"{"dynamic_port":2222,"discord_token":"00112233445566778899aabbccddeeff"}"#;
        fs::write(dir.join("config.bak"), text).unwrap();
        KEEP_FAILS.with(|fails| fails.set(true));
        let blocked = Config::read(&target);
        KEEP_FAILS.with(|fails| fails.set(false));
        assert_eq!(blocked.dynamic_port, 2222);
        assert!(blocked.no_save, "nothing may be saved over the only copy of the secrets");
        assert!(blocked.load_problem.as_deref().is_some_and(|p| p.contains("nothing is saved")));
        // The same for the settings file itself.
        fs::write(&target, text).unwrap();
        KEEP_FAILS.with(|fails| fails.set(true));
        let primary = Config::read(&target);
        KEEP_FAILS.with(|fails| fails.set(false));
        assert!(primary.no_save);
        // Kept, saves carry on as before.
        assert!(!Config::read(&target).no_save);
        let _ = fs::remove_dir_all(&dir);
    }

    pub(super) fn at(hour: u32) -> chrono::NaiveDateTime {
        chrono::NaiveDate::from_ymd_opt(2026, 1, 1)
            .unwrap()
            .and_hms_opt(hour, 0, 0)
            .unwrap()
    }

    #[test]
    fn a_junction_to_another_servers_backup_folder_is_shared() {
        let (root, _) = settings_in("backup-alias");
        std::fs::create_dir_all(root.join("real")).unwrap();
        let server = |name: &str, folder: &Path| Server {
            name: name.into(),
            folder: "C:/Ark/A".into(),
            backup_dir: folder.to_string_lossy().into_owned(),
            map: "TheIsland_WP".into(),
            ..Server::default()
        };
        let one = server("One", &root.join("real"));
        #[cfg(target_os = "linux")]
        std::fs::create_dir_all(one.backups_dir()).unwrap();
        let same = root.join(if cfg!(windows) { "REAL/" } else { "real/." });
        let config = Config {
            servers: vec![one.clone(), server("Two", &same)],
            ..Config::default()
        };
        assert_eq!(
            backup_sharer(&one.backups_dir(), &config.backup_folders(&one, 0)).0.as_deref(),
            Some("Two"),
            "as written"
        );
        let config = Config {
            servers: vec![one.clone(), server("Two", &root.join("elsewhere"))],
            ..Config::default()
        };
        #[cfg(target_os = "linux")]
        std::fs::create_dir_all(config.servers[1].backups_dir()).unwrap();
        assert_eq!(backup_sharer(&one.backups_dir(), &config.backup_folders(&one, 0)).0, None);
        #[cfg(windows)]
        if !crate::paths::junction(&root.join("link"), &root.join("real")) {
            eprintln!("skipped: couldn't make a junction");
            return;
        }
        #[cfg(target_os = "linux")]
        std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
        let config = Config {
            servers: vec![one.clone(), server("Two", &root.join("link"))],
            ..Config::default()
        };
        assert_eq!(
            backup_sharer(&one.backups_dir(), &config.backup_folders(&one, 0)).0.as_deref(),
            Some("Two"),
            "through a junction"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[test]
    fn the_asking_server_is_found_by_id_and_an_unreachable_drive_stops_pruning() {
        let server = |name: &str, id: &str, folder: &str| Server {
            name: name.into(),
            endpoint: id.into(),
            folder: "C:/Ark/A".into(),
            backup_dir: folder.into(),
            map: "TheIsland_WP".into(),
            ..Server::default()
        };
        let shared = std::env::temp_dir().join(format!("hub-backup-by-id-{}", std::process::id()));
        let one = server("One", "one", &shared.to_string_lossy());
        // One was removed while its worker ran, so Two now sits where One was.
        let config = Config {
            servers: vec![server("Two", "two", &shared.to_string_lossy())],
            ..Config::default()
        };
        assert_eq!(
            backup_sharer(&one.backups_dir(), &config.backup_folders(&one, 0)).0.as_deref(),
            Some("Two")
        );
        // A drive that isn't there now may be this very folder once it is.
        let Some(drive) = ('D'..='Z')
            .map(|letter| format!("{letter}:\\"))
            .find(|root| !Path::new(root).exists())
        else {
            return;
        };
        let config = Config {
            servers: vec![one.clone(), server("Away", "away", &format!("{drive}Backups"))],
            ..Config::default()
        };
        let (shared, unchecked) = backup_sharer(&one.backups_dir(), &config.backup_folders(&one, 0));
        assert_eq!(shared.as_deref(), Some("Away"));
        assert!(unchecked.iter().any(|line| line.contains("can't be reached")), "{unchecked:?}");
    }

    #[test]
    fn an_own_folder_or_a_peer_folder_that_cannot_be_checked_stops_pruning() {
        let (root, _) = settings_in("backup-fail-closed");
        for folder in ["gone", "locked/inner", "mine"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        let peer = vec![("Two".to_string(), root.join("elsewhere"))];
        // This server's own folder leads through a link to a folder that's gone.
        if !crate::paths::junction(&root.join("dead"), &root.join("gone")) {
            eprintln!("skipped: couldn't make a junction");
            return;
        }
        std::fs::remove_dir(root.join("gone")).unwrap();
        let (shared, unchecked) = backup_sharer(&root.join("dead").join("TheIsland_WP"), &peer);
        assert_eq!(shared.as_deref(), Some(UNCHECKED_SHARER));
        assert!(unchecked[0].contains("aren't pruned"), "{unchecked:?}");
        assert_eq!(
            backup_sharer(&root.join("dead").join("TheIsland_WP"), &[]).0,
            None,
            "with no other server, nothing can share it"
        );
        // Another server's folder that can't be read may be this very one.
        let locked = root.join("locked").join("inner");
        let user = std::env::var("USERNAME").unwrap_or_default();
        let deny = std::process::Command::new("icacls")
            .arg(&locked)
            .args(["/deny", &format!("{user}:(F)")])
            .output();
        if deny.is_ok_and(|out| out.status.success()) && crate::paths::Real::of(&locked).is_err() {
            let (shared, unchecked) = backup_sharer(&root.join("mine"), &[("Three".to_string(), locked.clone())]);
            assert_eq!(shared.as_deref(), Some("Three"), "{unchecked:?}");
        } else {
            eprintln!("skipped: couldn't make a folder that can't be read");
        }
        let _ = std::process::Command::new("icacls")
            .arg(&locked)
            .args(["/remove:d", &user])
            .output();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn one_unreadable_backup_folder_does_not_stop_every_prune() {
        let (root, _) = settings_in("backup-unreadable");
        for folder in ["a/real", "a/gone", "b/gone"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        let (near, far) = (root.join("a").join("dead"), root.join("b").join("dead"));
        if !crate::paths::junction(&near, &root.join("a").join("gone")) || !crate::paths::junction(&far, &root.join("b").join("gone")) {
            eprintln!("skipped: couldn't make a junction");
            return;
        }
        // Links to folders that are gone, which can't be told apart from anything on disk.
        std::fs::remove_dir(root.join("a").join("gone")).unwrap();
        std::fs::remove_dir(root.join("b").join("gone")).unwrap();
        let server = |name: &str, folder: &Path| Server {
            name: name.into(),
            folder: "C:/Ark/A".into(),
            backup_dir: folder.to_string_lossy().into_owned(),
            map: "TheIsland_WP".into(),
            ..Server::default()
        };
        let one = server("One", &root.join("a").join("real"));
        let config = Config {
            servers: vec![one.clone(), server("Far", &far)],
            ..Config::default()
        };
        let (shared, unchecked) = backup_sharer(&one.backups_dir(), &config.backup_folders(&one, 0));
        assert_eq!(shared, None, "a broken folder nowhere near isn't shared");
        assert!(
            unchecked.len() == 1 && unchecked[0].contains("Far's backup folder"),
            "{unchecked:?}"
        );
        // Beside this server's own, it might be the same folder.
        let config = Config {
            servers: vec![one.clone(), server("Near", &near)],
            ..Config::default()
        };
        assert_eq!(
            backup_sharer(&one.backups_dir(), &config.backup_folders(&one, 0)).0.as_deref(),
            Some("Near")
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn settings_copies_are_spaced_out_and_limited() {
        let (dir, target) = settings_in("copies");
        fs::write(&target, "{}").unwrap();
        let folder = dir.join(COPIES_FOLDER);
        keep_copy(&target, at(5), false).unwrap();
        keep_copy(&target, at(5) + chrono::TimeDelta::minutes(30), false).unwrap();
        assert_eq!(copies_in(&folder).len(), 1, "too soon after the last");
        keep_copy(&target, at(5) + chrono::TimeDelta::minutes(40), true).unwrap();
        assert_eq!(copies_in(&folder).len(), 2, "a restore always keeps one");
        keep_copy(&target, at(1), false).unwrap();
        assert_eq!(copies_in(&folder).len(), 3, "a clock set back mustn't stop copies");
        for day in 2..100 {
            let when = chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap().and_hms_opt(0, 0, 0).unwrap() + chrono::TimeDelta::days(day);
            keep_copy(&target, when, false).unwrap();
        }
        assert_eq!(copies_in(&folder).len(), COPIES_KEPT);
        fs::write(&target, "broken").unwrap();
        let newest = copies_in(&folder)[0].1;
        keep_copy(&target, newest + chrono::TimeDelta::days(1), false).unwrap();
        assert_eq!(copies_in(&folder)[0].1, newest, "a damaged file mustn't push out a good copy");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_clock_set_back_keeps_the_copies_it_makes() {
        let (dir, target) = settings_in("clock");
        fs::write(&target, "{}").unwrap();
        let day = |n: i64| chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap().and_hms_opt(0, 0, 0).unwrap() + chrono::TimeDelta::days(n);
        for n in 10..10 + COPIES_KEPT as i64 {
            keep_copy(&target, day(n), false).unwrap();
        }
        keep_copy(&target, day(1), false).unwrap();
        let folder = dir.join(COPIES_FOLDER);
        assert!(
            copies_in(&folder).iter().any(|(_, at)| *at == day(1)),
            "the new copy mustn't be pruned at once"
        );
        keep_copy(&target, day(1) + chrono::TimeDelta::minutes(5), false).unwrap();
        assert_eq!(copies_in(&folder).len(), COPIES_KEPT + 1, "one copy per gap, as before");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn staging_collisions_and_failed_writes_leave_unowned_files_alone() {
        let (dir, target) = settings_in("temps");
        let outside = dir.join("identity.pem");
        let occupied = dir.join("occupied.tmp");
        let candidate = dir.join("unused.tmp");
        fs::write(&outside, b"untouched").unwrap();
        fs::hard_link(&outside, &occupied).unwrap();
        fs::write(&target, b"old").unwrap();
        let names = || [occupied.clone(), candidate.clone()];
        assert!(write_from_candidates(
            names(),
            create_scratch,
            |file| {
                file.write_all(b"partial")?;
                Err(io::Error::other("stopped"))
            },
            |source| publish_file(source, &target, true, true),
        )
        .is_err());
        assert_eq!(fs::read(&target).unwrap(), b"old");
        assert!(!candidate.exists());
        write_from_candidates(
            names(),
            create_scratch,
            |file| file.write_all(b"new"),
            |source| publish_file(source, &target, true, true),
        )
        .unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(fs::read(&occupied).unwrap(), b"untouched");
        assert_eq!(fs::read(&outside).unwrap(), b"untouched");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn history_keeps_same_second_undo_points_and_never_rotates_unrelated_entries() {
        let (dir, _) = settings_in("history-unique");
        let history = dir.join(COPIES_FOLDER);
        fs::create_dir_all(&history).unwrap();
        let target = dir.join("config.json");
        let when = at(5);
        let formatted = when.format(COPY_STAMP);
        let other = history.join(format!("config-{formatted}.notes"));
        let directory = history.join(format!("config-{formatted}-2.json"));
        fs::write(&other, b"note").unwrap();
        fs::create_dir(&directory).unwrap();
        fs::write(&target, b"{\"web_port\":9000}").unwrap();
        keep_copy(&target, when, true).unwrap();
        fs::write(&target, b"{\"web_port\":9001}").unwrap();
        keep_copy(&target, when, true).unwrap();
        let copies = copies_in(&history);
        assert_eq!(copies.len(), 2);
        assert_eq!(fs::read(&copies[0].0).unwrap(), b"{\"web_port\":9001}");
        assert_eq!(fs::read(&copies[1].0).unwrap(), b"{\"web_port\":9000}");
        for day in 1..=COPIES_KEPT {
            keep_copy(&target, when + chrono::TimeDelta::days(day as i64), true).unwrap();
        }
        assert_eq!(copies_in(&history).len(), COPIES_KEPT);
        assert_eq!(fs::read(other).unwrap(), b"note");
        assert!(directory.is_dir());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn save_never_replaces_a_loadable_file_with_bytes_at_the_load_limit() {
        let (dir, target) = settings_in("config-size");
        let spare = target.with_extension("bak");
        fs::write(&target, b"{}").unwrap();
        fs::write(&spare, b"{\"web_port\":9000}").unwrap();
        let config = Config::default();
        let size = settings_bytes(&config, MAX_SETTINGS).unwrap().len() as u64;
        assert!(config.save_at(&target, size).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"{}");
        assert_eq!(fs::read(&spare).unwrap(), b"{\"web_port\":9000}");
        assert!(!target.with_file_name(COPIES_FOLDER).exists());
        assert_eq!(config.save_at(&target, size + 1).unwrap(), SaveOutcome::Persisted);
        assert_eq!(fs::metadata(&target).unwrap().len(), size);
        let disabled = Config { no_save: true, ..config };
        assert_eq!(disabled.save_at(&target, size + 1).unwrap(), SaveOutcome::Disabled);
        assert!(SaveOutcome::Disabled.require_persisted().is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn two_bad_files_set_aside_together_both_stay() {
        let (dir, target) = settings_in("aside");
        for text in ["one", "two", "three"] {
            fs::write(&target, text).unwrap();
            set_aside(&target).unwrap();
        }
        let kept = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("config.bad-"))
            .count();
        assert_eq!(kept, 3);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_five_newest_set_aside_files_are_kept() {
        let (dir, target) = settings_in("aside-cap");
        // Older copies from earlier days, plus files the person named themselves.
        for day in 1..=4 {
            fs::write(dir.join(format!("config.bad-2020010{day}-120000.json")), "old").unwrap();
        }
        fs::write(dir.join("config.bad-mine.json"), "keep").unwrap();
        let manual = "config.bad-20200101-120000-02.json";
        fs::write(dir.join(manual), "keep").unwrap();
        for text in ["one", "two", "three"] {
            fs::write(&target, text).unwrap();
            set_aside(&target).unwrap();
        }
        let names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names
                .iter()
                .filter(|n| n.starts_with("config.bad-") && *n != "config.bad-mine.json" && *n != manual)
                .count(),
            5
        );
        assert!(
            names.iter().any(|n| n == "config.bad-mine.json"),
            "a name this app didn't make is left alone"
        );
        assert!(names.iter().any(|n| n == manual), "generated suffixes never have leading zeros");
        assert!(
            !names
                .iter()
                .any(|n| n == "config.bad-20200101-120000.json" || n == "config.bad-20200102-120000.json"),
            "the oldest go first"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lost_settings_come_back_from_the_newest_copy_that_reads() {
        let (dir, target) = settings_in("rescue");
        fs::create_dir_all(dir.join(COPIES_FOLDER)).unwrap();
        assert!(
            Config::read(&target).load_problem.is_none(),
            "a first start has nothing to bring back"
        );
        let copy = |hour: u32, text: &str| {
            fs::write(
                dir.join(COPIES_FOLDER).join(format!("config-{}.json", at(hour).format(COPY_STAMP))),
                text,
            )
            .unwrap()
        };
        copy(1, "{\"dynamic_port\":1111}");
        copy(2, "broken");
        let lost = Config::read(&target);
        assert!(lost.load_problem.is_some());
        assert_eq!(lost.dynamic_port, 1111);
        fs::write(&target, "broken").unwrap();
        let damaged = Config::read(&target);
        assert_eq!(damaged.dynamic_port, 1111);
        fs::write(dir.join("config.bak"), "{\"dynamic_port\":2222}").unwrap();
        assert_eq!(Config::read(&target).dynamic_port, 2222, "the spare is newer than any copy");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn secrets_that_cant_be_read_keep_the_file_they_came_from() {
        let (dir, target) = settings_in("unreadable");
        let kept = || {
            fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("config.unreadable-")))
                .collect::<Vec<_>>()
        };
        // A readable secret and empty ones leave nothing behind.
        fs::write(
            &target,
            serde_json::to_vec(&Config {
                discord_token: "token".into(),
                ..Config::default()
            })
            .unwrap(),
        )
        .unwrap();
        let fine = Config::read(&target);
        assert_eq!(fine.discord_token, "token");
        assert!(fine.load_problem.is_none() && kept().is_empty());
        // Valid hex, but not something this Windows user's DPAPI made.
        let text = r#"{"discord_token":"00112233445566778899aabbccddeeff","curseforge_key":""}"#;
        fs::write(&target, text).unwrap();
        let blank = Config::read(&target);
        assert!(blank.discord_token.is_empty());
        assert!(blank
            .load_problem
            .as_deref()
            .is_some_and(|problem| problem.contains("config.unreadable-")));
        let copies = kept();
        assert_eq!(copies.len(), 1);
        assert_eq!(fs::read(&copies[0]).unwrap(), text.as_bytes());
        assert_eq!(fs::read(&target).unwrap(), text.as_bytes(), "copied, not moved");
        let reused = Config::read(&target);
        assert_eq!(kept(), copies, "the same file again reuses its copy");
        assert!(reused
            .load_problem
            .as_deref()
            .is_some_and(|problem| problem.contains(&*copies[0].file_name().unwrap().to_string_lossy())));
        let changed = r#"{"discord_token":"ffeeddccbbaa99887766554433221100"}"#;
        fs::write(&target, changed).unwrap();
        let again = Config::read(&target);
        assert_eq!(kept().len(), 2, "a different file gets its own copy");
        assert_eq!(fs::read(&copies[0]).unwrap(), text.as_bytes(), "an earlier copy is never replaced");
        let newer = kept().into_iter().find(|p| *p != copies[0]).unwrap();
        assert_eq!(fs::read(&newer).unwrap(), changed.as_bytes());
        assert!(again
            .load_problem
            .as_deref()
            .is_some_and(|problem| problem.contains(&*newer.file_name().unwrap().to_string_lossy())));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preview_load_touches_nothing() {
        let (dir, target) = settings_in("ui25");
        // A server with no address name, which a normal load would save back, and a restore waiting.
        let text = r#"{"servers":[{"name":"One"}]}"#;
        fs::write(&target, text).unwrap();
        let staged = dir.join(STAGED_FILE);
        fs::write(&staged, r#"{"dynamic_port":4321}"#).unwrap();
        let preview = Config::preview_at(&target);
        assert_eq!(preview.servers.len(), 1);
        assert!(!preview.servers[0].endpoint.is_empty(), "named in memory only");
        assert!(preview.no_save && preview.save().is_ok());
        assert_eq!(fs::read(&target).unwrap(), text.as_bytes());
        assert!(staged.is_file(), "the waiting restore isn't consumed");
        // A damaged file isn't set aside either.
        fs::write(&target, "broken").unwrap();
        fs::write(dir.join("config.bak"), r#"{"dynamic_port":2222}"#).unwrap();
        assert_eq!(Config::preview_at(&target).dynamic_port, 2222);
        assert_eq!(fs::read(&target).unwrap(), b"broken");
        let mut names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["config.bak", "config.json", STAGED_FILE]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recovered_spare_with_unreadable_secrets_is_kept() {
        let (dir, target) = settings_in("data13");
        let kept = || {
            fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("config.unreadable-")))
                .collect::<Vec<_>>()
        };
        // Only a spare is left, and its secret was saved by another Windows user.
        let text = r#"{"dynamic_port":2222,"discord_token":"00112233445566778899aabbccddeeff"}"#;
        fs::write(dir.join("config.bak"), text).unwrap();
        let loaded = Config::read(&target);
        assert_eq!(loaded.dynamic_port, 2222);
        assert!(loaded.discord_token.is_empty());
        let copies = kept();
        assert_eq!(copies.len(), 1, "the spare's exact bytes are kept before saves resume");
        assert_eq!(fs::read(&copies[0]).unwrap(), text.as_bytes());
        assert!(loaded.load_problem.as_deref().is_some_and(|p| p.contains("config.unreadable-")));
        // A history copy is kept the same way, in the settings folder rather than the history's.
        fs::remove_file(dir.join("config.bak")).unwrap();
        for copy in kept() {
            fs::remove_file(copy).unwrap();
        }
        let history = dir.join(COPIES_FOLDER);
        fs::create_dir_all(&history).unwrap();
        let stamp = chrono::Local::now().naive_local().format(COPY_STAMP);
        fs::write(history.join(format!("config-{stamp}.json")), text).unwrap();
        let from_copy = Config::read(&target);
        assert_eq!(from_copy.dynamic_port, 2222);
        let copies = kept();
        assert_eq!(copies.len(), 1);
        assert_eq!(fs::read(&copies[0]).unwrap(), text.as_bytes());
        // A damaged file replaced by such a spare keeps the spare too.
        for copy in copies {
            fs::remove_file(copy).unwrap();
        }
        fs::write(&target, "broken").unwrap();
        fs::write(dir.join("config.bak"), text).unwrap();
        let replaced = Config::read(&target);
        assert_eq!(replaced.dynamic_port, 2222);
        assert_eq!(kept().len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn administrator_rights_follow_the_settings_about_to_be_used() {
        let (dir, target) = settings_in("admin");
        assert!(!Config::admin_wanted(&target));
        fs::write(&target, "broken").unwrap();
        fs::write(dir.join("config.bak"), "{\"run_as_admin\":true}").unwrap();
        assert!(Config::admin_wanted(&target), "a damaged file gives way to the last good copy");
        fs::write(&target, "{\"run_as_admin\":false}").unwrap();
        assert!(!Config::admin_wanted(&target));
        fs::write(dir.join(STAGED_FILE), "{\"run_as_admin\":true}").unwrap();
        assert!(Config::admin_wanted(&target), "a chosen copy is what opens next");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cpus_above_the_first_group_are_kept_apart_from_the_mask() {
        let mut server = Server::default();
        assert!(!server.cpus_limited());
        server.cpu_mask = 1 << 63;
        assert!(server.cpus_limited(), "a CPU in the first group counts");
        server.cpu_mask = 0;
        server.cpu_extra = vec![64];
        assert!(server.cpus_limited(), "a CPU in another group still counts");
        server.cpu_extra.clear();
        assert!(!server.cpus_limited());
    }

    #[test]
    fn ports_that_cant_work_go_back_to_their_defaults() {
        let ports = |text: &str| {
            let server: Server = serde_json::from_str(text).unwrap();
            (server.port, server.rcon_port)
        };
        assert_eq!(ports("{\"port\":70000,\"rcon_port\":-1}"), (7777, 27020));
        assert_eq!(ports("{\"port\":0,\"rcon_port\":0}"), (7777, 0), "only RCON may be 0");
        assert_eq!(ports("{\"port\":\"7790\",\"rcon_port\":\"none\"}"), (7790, 27020));
        assert_eq!(ports("{\"port\":7790,\"rcon_port\":27030}"), (7790, 27030));
        assert_eq!(ports("{}"), (Server::default().port, Server::default().rcon_port));
    }

    #[test]
    fn a_server_inside_the_update_cache_turns_the_cache_off() {
        let mut config = Config {
            servers: vec![Server::default()],
            ..Config::default()
        };
        assert!(config.shared_download().is_some());
        config.servers[0].folder = config.update_cache().join("Mine").to_string_lossy().into_owned();
        assert!(config.shared_download().is_none());
    }

    #[test]
    fn backups_or_cluster_data_inside_the_update_cache_turn_the_cache_off() {
        let mut config = Config {
            servers: vec![Server {
                folder: "D:/Elsewhere/Server".into(),
                ..Server::default()
            }],
            ..Config::default()
        };
        assert!(!config.server_in_update_cache());
        config.servers[0].backup_dir = config.update_cache().join("Backups").to_string_lossy().into_owned();
        assert!(config.server_in_update_cache() && config.shared_download().is_none(), "backups");
        config.servers[0].backup_dir.clear();
        config.servers[0].cluster_dir = config.update_cache().to_string_lossy().into_owned();
        assert!(
            config.server_in_update_cache() && config.shared_download().is_none(),
            "cluster data"
        );
    }

    #[test]
    fn cleaning_removes_repeats_and_keeps_the_settings() {
        let (dir, target) = settings_in("clean");
        fs::write(
            &target,
            "{\"dynamic_port\":4444,\"servers\":[{\"port\":0,\"manual_times\":[\"06:00\",\"07:00\",\"06:00\"]}]}",
        )
        .unwrap();
        Config::clean_at(&target).unwrap();
        let cleaned = Config::parse(&target).unwrap();
        assert_eq!(cleaned.dynamic_port, 4444);
        assert_eq!(cleaned.servers[0].manual_times, ["06:00", "07:00"]);
        assert_eq!(cleaned.servers[0].port, 7777, "a game port of 0 can't work");
        assert!(
            fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .any(|entry| entry.file_name().to_string_lossy().starts_with("config.bad-")),
            "the file is kept to one side"
        );
        fs::write(&target, "broken").unwrap();
        assert!(Config::clean_at(&target).is_err());
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "broken",
            "a file that can't be read is left alone"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_file_with_only_broken_copies_waits_for_a_choice() {
        let (dir, target) = settings_in("missing");
        fs::create_dir_all(dir.join(COPIES_FOLDER)).unwrap();
        assert!(Config::read(&target).recovery.is_none(), "a first run starts blank");
        fs::write(
            dir.join(COPIES_FOLDER).join(format!("config-{}.json", at(1).format(COPY_STAMP))),
            "broken",
        )
        .unwrap();
        let held = Config::read(&target);
        assert!(held.recovery.is_some() && held.no_save);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_that_cant_be_used_wait_for_a_choice() {
        let (dir, target) = settings_in("recovery");
        fs::create_dir_all(dir.join(COPIES_FOLDER)).unwrap();
        fs::write(&target, "broken").unwrap();
        let held = Config::read(&target);
        assert!(held.recovery.is_some() && held.no_save);
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "broken",
            "nothing changes until a choice is made"
        );
        assert!(held.save().is_ok());
        assert_eq!(fs::read_to_string(&target).unwrap(), "broken");

        let copy = dir.join(COPIES_FOLDER).join(format!("config-{}.json", at(1).format(COPY_STAMP)));
        fs::write(&copy, "{\"dynamic_port\":1111}").unwrap();
        fs::File::create(&target).unwrap().set_len(MAX_SETTINGS).unwrap();
        assert!(Config::parse(&target).is_none());
        let large = Config::read(&target);
        assert!(
            large.recovery.as_deref().is_some_and(|text| text.contains("large")),
            "a copy isn't swapped in for a file that may be fine"
        );
        assert_eq!(fs::metadata(&target).unwrap().len(), MAX_SETTINGS);

        Config::start_fresh_at(&target).unwrap();
        let fresh = Config::read(&target);
        assert!(fresh.recovery.is_none() && !fresh.no_save);
        assert_ne!(fresh.dynamic_port, 1111, "defaults were chosen, so the old copy stays away");
        let kept = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("config.bad-"))
            .count();
        assert_eq!(kept, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_a_copy_from_the_history_can_be_restored() {
        let (dir, target) = settings_in("stage");
        fs::create_dir_all(dir.join(COPIES_FOLDER)).unwrap();
        let outside = dir.join("config-20260101-010000.json");
        fs::write(&outside, "{}").unwrap();
        assert!(Config::stage_copy(&target, &outside).is_err());
        let listed = dir.join(COPIES_FOLDER).join("config-20260101-010000.json");
        fs::write(&listed, "{}").unwrap();
        assert!(Config::stage_copy(&target, &listed).is_ok());
        assert!(dir.join(STAGED_FILE).is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn copy_folders_skip_taken_ones_and_never_sit_inside_the_source() {
        let (root, _) = settings_in("ui19");
        let source = format!("{}\\A\\", root.display());
        let bare = source.trim_end_matches('\\').to_string();
        // A trailing slash doesn't put the copy inside the source.
        assert_eq!(free_copy(&source, std::slice::from_ref(&source)), Some(format!("{bare} copy")));
        // An unregistered install already on disk is not offered.
        fs::create_dir_all(format!("{bare} copy")).unwrap();
        assert_eq!(free_copy(&source, std::slice::from_ref(&source)), Some(format!("{bare} copy 2")));
        // Configured folders count whatever their slashes, trailing separator or case.
        let configured = [source.clone(), format!("{bare} copy 2/").replace('\\', "/").to_uppercase()];
        assert_eq!(free_copy(&source, &configured), Some(format!("{bare} copy 3")));
        // A drive root has no sibling: neither "C: copy" nor a folder inside the source is offered.
        assert_eq!(free_copy("C:\\", &[]), None);
        assert_eq!(free_copy("C:", &[]), None);
        assert_eq!(free_copy("", &[]), None);
        // A share's root has no copy folder because "copy" would name another share.
        for root in ["\\\\nas\\ark", "\\\\nas\\ark\\", "//nas/ark"] {
            assert_eq!(free_copy(root, &[]), None, "{root}");
        }
        // At most 50 names are tried, so a slow share isn't asked about endless candidates.
        let all_taken: Vec<String> = (1..=50).map(|n| copy_name(&bare, n)).chain([bare.clone()]).collect();
        assert_eq!(free_copy(&bare, &all_taken), None);
        assert!(free_copy(&bare, &all_taken[..49]).is_some());
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn a_called_off_restore_is_not_applied_later() {
        let (dir, target) = settings_in("unstage");
        fs::create_dir_all(dir.join(COPIES_FOLDER)).unwrap();
        fs::write(&target, "{\"dynamic_port\":1111}").unwrap();
        let listed = dir.join(COPIES_FOLDER).join("config-20260101-010000.json");
        fs::write(&listed, "{\"dynamic_port\":2222}").unwrap();
        Config::unstage_at(&target).unwrap();
        Config::stage_copy(&target, &listed).unwrap();
        Config::unstage_at(&target).unwrap();
        assert!(Config::take_staged(&target, at(0)).is_none(), "nothing is left waiting");
        assert!(fs::read_to_string(&target).unwrap().contains("1111"));
        // A staged file that can't be deleted (another program holds it) is marked, and never applied.
        Config::stage_copy(&target, &listed).unwrap();
        {
            use std::os::windows::fs::OpenOptionsExt;
            let _held = fs::OpenOptions::new().read(true).share_mode(0).open(dir.join(STAGED_FILE)).unwrap();
            assert!(!Config::unstage_at(&target).unwrap(), "marked, not deleted");
            // A replacement that can't be staged leaves the marker, so the cancelled restore stays cancelled.
            assert!(Config::stage_copy(&target, &listed).is_err());
            assert!(dir.join(CANCELLED_FILE).exists());
            let note = Config::take_staged(&target, at(1)).unwrap();
            assert!(note.contains("called off"), "{note}");
            assert!(
                fs::read_to_string(&target).unwrap().contains("1111"),
                "the held restore wasn't applied"
            );
        }
        assert!(Config::take_staged(&target, at(2)).unwrap().contains("called off"));
        assert!(
            !dir.join(STAGED_FILE).exists() && !dir.join(CANCELLED_FILE).exists(),
            "dropped once it could be"
        );
        assert!(fs::read_to_string(&target).unwrap().contains("1111"));
        // A new restore after a called-off one is not dropped by its marker.
        Config::stage_copy(&target, &listed).unwrap();
        assert!(Config::take_staged(&target, at(3)).unwrap().contains("back"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_chosen_copy_does_not_bring_back_why_servers_were_down() {
        let (dir, target) = settings_in("staged-marks");
        fs::write(&target, "{}").unwrap();
        let old = "{\"dynamic_port\":2222,\"down_marks\":{\"a\":{\"at\":1000,\"planned\":true}}}";
        fs::write(dir.join(STAGED_FILE), old).unwrap();
        assert_eq!(Config::parse(&dir.join(STAGED_FILE)).unwrap().down_marks.len(), 1);
        assert!(Config::take_staged(&target, at(0)).unwrap().starts_with(EARLIER_BACK));
        let back = Config::parse(&target).unwrap();
        assert_eq!((back.dynamic_port, back.down_marks.len()), (2222, 0));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_chosen_copy_neither_ends_nor_brings_back_a_held_build() {
        let (dir, target) = settings_in("staged-held");
        fs::write(&target, "{\"held_builds\":{\"b\":{\"first\":\"a\",\"build\":\"5\",\"at\":1000}}}").unwrap();
        let old = "{\"dynamic_port\":2222,\"held_builds\":{\"c\":{\"first\":\"a\",\"build\":\"3\",\"at\":1}}}";
        fs::write(dir.join(STAGED_FILE), old).unwrap();
        assert!(Config::take_staged(&target, at(0)).unwrap().starts_with(EARLIER_BACK));
        let back = Config::parse(&target).unwrap();
        let held = HeldBuild {
            first: "a".into(),
            build: "5".into(),
            at: 1000,
        };
        assert_eq!((back.dynamic_port, back.held_builds), (2222, BTreeMap::from([("b".into(), held)])));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_chosen_copy_replaces_the_settings_and_keeps_them() {
        let (dir, target) = settings_in("staged");
        fs::write(&target, "{\"dynamic_port\":1111}").unwrap();
        assert!(Config::take_staged(&target, at(0)).is_none(), "nothing waiting");
        fs::write(dir.join(STAGED_FILE), "{\"dynamic_port\":2222}").unwrap();
        assert!(Config::take_staged(&target, at(0)).is_some());
        assert!(fs::read_to_string(&target).unwrap().contains("2222"));
        let copies = copies_in(&dir.join(COPIES_FOLDER));
        assert!(fs::read_to_string(&copies[0].0).unwrap().contains("1111"));
        fs::write(dir.join(STAGED_FILE), "broken").unwrap();
        assert!(Config::take_staged(&target, at(1)).is_some());
        assert!(
            fs::read_to_string(&target).unwrap().contains("2222"),
            "a broken copy changes nothing"
        );
        assert!(!dir.join(STAGED_FILE).exists());
        fs::File::create(&target).unwrap().set_len(MAX_SETTINGS).unwrap();
        fs::write(dir.join(STAGED_FILE), "{\"dynamic_port\":3333}").unwrap();
        let copies_before = copies_in(&dir.join(COPIES_FOLDER)).len();
        assert!(Config::take_staged(&target, at(2)).is_some());
        assert!(fs::read_to_string(&target).unwrap().contains("3333"));
        assert_eq!(
            copies_in(&dir.join(COPIES_FOLDER)).len(),
            copies_before,
            "an oversized file stays out of the history"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_chosen_copy_keeps_the_current_ai_tool_access() {
        let dir = std::env::temp_dir().join(format!("hub-staged-access-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("config.json");
        let server = |endpoint: &str, tool_access: u8| serde_json::json!({ "endpoint": endpoint, "tool_access": tool_access });
        let now = serde_json::json!({ "cli_enabled": false, "cli_allow_risky": false, "servers": [server("a", 0), server("b", 1)] });
        fs::write(&target, now.to_string()).unwrap();
        // Back then tools were on, risky actions allowed and every server under their control.
        let earlier = serde_json::json!({ "dynamic_port": 2222, "cli_enabled": true, "cli_allow_risky": true, "servers": [server("a", 2), server("b", 2), server("gone", 2)] });
        fs::write(dir.join(STAGED_FILE), earlier.to_string()).unwrap();
        assert!(Config::take_staged(&target, at(0)).unwrap().contains("back"));
        let restored = Config::parse(&target).unwrap();
        assert_eq!(restored.dynamic_port, 2222);
        assert!(!restored.cli_enabled && !restored.cli_allow_risky);
        assert_eq!(restored.servers.iter().map(|s| s.tool_access).collect::<Vec<_>>(), [0, 1, 0]);
        let _ = fs::remove_dir_all(&dir);
    }

    fn f3_key(name: &str, access: u8) -> ApiKey {
        ApiKey {
            description: name.into(),
            key: format!("fixture-{name}"),
            access,
            ..ApiKey::default()
        }
    }

    /// Settings holding these keys, as saved.
    fn f3_saved(keys: Vec<ApiKey>) -> serde_json::Value {
        serde_json::to_value(&Config {
            api_keys: keys,
            ..Config::default()
        })
        .unwrap()
    }

    /// Restores `earlier` over a settings file holding `now`: the note and each key's level afterwards.
    fn f3_restore(name: &str, now: &str, earlier: &serde_json::Value) -> (String, Vec<(String, u8)>) {
        let (dir, target) = settings_in(name);
        fs::write(&target, now).unwrap();
        let mut earlier = earlier.clone();
        earlier["dynamic_port"] = 2222.into();
        fs::write(dir.join(STAGED_FILE), earlier.to_string()).unwrap();
        let note = Config::take_staged(&target, at(0)).unwrap();
        let restored = Config::parse(&target).unwrap();
        assert_eq!(restored.dynamic_port, 2222, "the rest of the settings come from the copy");
        let _ = fs::remove_dir_all(&dir);
        (note, restored.api_keys.iter().map(|k| (k.description.clone(), k.access)).collect())
    }

    fn f3_levels(levels: &[(&str, u8)]) -> Vec<(String, u8)> {
        levels.iter().map(|(name, access)| (name.to_string(), *access)).collect()
    }

    #[test]
    #[cfg(feature = "desktop")]
    fn new_desktops_mask_addresses_and_keep_explicit_preferences() {
        assert!(Config::fresh().hide_public_ip);
        let existing: Config = serde_json::from_str(r#"{"hide_public_ip":false}"#).unwrap();
        assert!(!existing.hide_public_ip);
    }

    #[test]
    fn restoring_replaces_the_whole_key_list_with_current_grants() {
        let now = f3_saved(vec![f3_key("watch", WATCH_ONLY), f3_key("new", CONTROL)]).to_string();
        let earlier = f3_saved(vec![
            f3_key("watch", CONTROL),
            f3_key("removed", CONTROL),
            f3_key("gone", WATCH_ONLY),
        ]);
        let (note, levels) = f3_restore("f3-restore", &now, &earlier);
        assert_eq!(note, EARLIER_BACK);
        assert_eq!(levels, f3_levels(&[("watch", WATCH_ONLY), ("new", CONTROL)]));
        let (_, levels) = f3_restore("f3-restore-broken", "{ not settings", &earlier);
        assert!(levels.is_empty());
    }

    #[test]
    fn restoring_does_not_reopen_lan_or_revert_a_password_rotation() {
        let (dir, target) = settings_in("restore-policy");
        let now = Config {
            web_enabled: true,
            web_user: "current".into(),
            bot_enabled: false,
            bot_guild: "current".into(),
            discord_token: "fixture-new".into(),
            web_port: 9944,
            web_password: "replacement-fixture".into(),
            ..Config::default()
        };
        let earlier = Config {
            web_enabled: true,
            web_lan: true,
            web_hosts: "old.invalid".into(),
            bot_guild: "old".into(),
            bot_permissions: BTreeMap::from([("start".into(), BotPermission::default())]),
            discord_token: "fixture-old".into(),
            web_password: "retired-fixture".into(),
            ..Config::default()
        };
        fs::write(&target, serde_json::to_vec(&now).unwrap()).unwrap();
        fs::write(dir.join(STAGED_FILE), serde_json::to_vec(&earlier).unwrap()).unwrap();
        assert_eq!(Config::take_staged(&target, at(0)).as_deref(), Some(EARLIER_BACK));
        let back = Config::parse(&target).unwrap();
        assert!(back.web_enabled && !back.web_lan && back.web_hosts.is_empty());
        assert_eq!(back.web_port, now.web_port);
        assert_eq!(back.web_user, now.web_user);
        assert_eq!(back.discord_token, now.discord_token);
        assert_eq!(back.bot_guild, now.bot_guild);
        assert!(!back.bot_enabled && back.bot_permissions.is_empty());
        assert_eq!(back.web_password, now.web_password);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[cfg(windows)]
    fn restore_cannot_revive_a_sealed_credential_or_drop_a_current_one() {
        for staged in [false, true] {
            let (dir, target) = settings_in("restore-sealed");
            let earlier = dir.join(STAGED_FILE);
            let raw = serde_json::to_value(Config {
                web_password: "fixture".into(),
                ..Config::default()
            })
            .unwrap();
            fs::write(if staged { &earlier } else { &target }, raw.to_string()).unwrap();
            fs::write(if staged { &target } else { &earlier }, "{}").unwrap();
            let result = unsealing_fails(|| Config::take_staged(&target, at(0))).unwrap();
            if staged {
                assert!(result.contains("couldn't be brought back"), "{result}");
                assert_eq!(fs::read_to_string(&target).unwrap(), "{}");
            } else {
                assert_eq!(result, EARLIER_BACK);
                assert_eq!(saved_json(&target)["web_password"], raw["web_password"]);
            }
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn only_unambiguous_server_ids_can_keep_privileges() {
        let granted = Server {
            endpoint: "one".into(),
            manage_admins: true,
            admins: vec!["current".into()],
            tool_access: CONTROL,
            ..Server::default()
        };
        for (live, old) in [(1, 1), (1, 2), (2, 1)] {
            let current = Config {
                servers: vec![granted.clone(); live],
                ..Config::default()
            };
            let mut copy = Config {
                servers: vec![
                    Server {
                        admins: vec!["old".into()],
                        ..granted.clone()
                    };
                    old
                ],
                ..Config::default()
            };
            assert!(copy.keep_access(&current));
            for server in copy.servers {
                if live == 1 && old == 1 {
                    assert!(server.manage_admins && server.admins == ["current"] && server.tool_access == CONTROL);
                } else {
                    assert!(!server.manage_admins && server.admins.is_empty() && server.tool_access == 0);
                }
            }
        }
    }

    #[test]
    fn automatic_recovery_never_reauthorizes_old_clients() {
        for damaged in [false, true] {
            let (dir, target) = settings_in("recover-policy");
            let old = Config {
                web_enabled: true,
                web_lan: true,
                web_password: "retired-fixture".into(),
                cli_enabled: true,
                cli_allow_risky: true,
                bot_guild: "old".into(),
                bot_permissions: BTreeMap::from([("start".into(), BotPermission::default())]),
                discord_token: "fixture-old".into(),
                api_keys: vec![f3_key("removed", CONTROL)],
                servers: vec![Server {
                    tool_access: CONTROL,
                    ..Server::default()
                }],
                ..Config::default()
            };
            fs::write(target.with_extension("bak"), serde_json::to_vec(&old).unwrap()).unwrap();
            if damaged {
                fs::write(&target, "{").unwrap();
            }
            let back = Config::read(&target);
            assert!(back.load_problem.unwrap().contains("access was reset"));
            assert!(!back.web_enabled && !back.web_lan && back.web_password.is_empty() && back.api_keys.is_empty());
            assert!(!back.cli_enabled && !back.cli_allow_risky && back.servers[0].tool_access == 0);
            assert!(!back.bot_enabled && back.bot_permissions.is_empty() && back.bot_guild.is_empty() && back.discord_token.is_empty());
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn reg_f3_a_key_saved_before_levels_keeps_full_rights_and_levels_survive_a_save() {
        let (dir, target) = settings_in("f3-levels");
        // A key as an earlier version saved it: sealed, with no level.
        let sealed = f3_saved(vec![f3_key("old", CONTROL)])["api_keys"][0]["key"].clone();
        let old = serde_json::json!({ "api_keys": [{ "description": "Bot", "key": sealed, "created": 1700000000, "last_used": 0 }] });
        let from = dir.join("old.json");
        fs::write(&from, old.to_string()).unwrap();
        let mut config = Config::parse(&from).unwrap();
        assert_eq!(
            (config.api_keys[0].key.as_str(), config.api_keys[0].access),
            ("fixture-old", CONTROL),
            "an existing key loads readable and keeps working as it did"
        );
        let made = new_api_key("Monitoring").unwrap();
        assert_eq!(made.access, WATCH_ONLY, "a new key only watches until it is given more");
        assert_eq!(ApiKey::default().access, 0, "a key made in code has no access until given some");
        config.api_keys.push(made);
        assert_eq!(config.save_at(&target, MAX_SETTINGS).unwrap(), SaveOutcome::Persisted);
        assert_eq!(saved_json(&target)["api_keys"][0]["access"], CONTROL);
        let back = Config::parse(&target).unwrap();
        assert_eq!(back.api_keys.iter().map(|k| k.access).collect::<Vec<_>>(), [CONTROL, WATCH_ONLY]);
        assert_eq!(back.api_keys[0].key, "fixture-old");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn w1_restored_settings_keep_the_live_wipe_date() {
        for live in [Some("2099-01-01".to_string()), None] {
            let current = Server {
                next_wipe: live.clone(),
                ..Server::default()
            };
            let backup = Server {
                next_wipe: Some("2026-11-04".into()),
                max_players: 5,
                ..Server::default()
            };
            let restored = current.with_settings_of(backup);
            assert_eq!(
                (restored.next_wipe, restored.max_players),
                (live, 5),
                "the date the wipe used up would come back"
            );
        }
    }

    #[test]
    fn settings_saved_with_silent_countdowns_load_with_chat_on() {
        let (dir, target) = settings_in("silent");
        for (chat, broadcast) in [(false, false), (false, true), (true, false)] {
            fs::write(
                &target,
                serde_json::to_string(&Config {
                    countdown_chat: chat,
                    countdown_broadcast: broadcast,
                    ..Config::default()
                })
                .unwrap(),
            )
            .unwrap();
            let config = Config::opened(&target, at(0));
            let silent = !chat && !broadcast;
            assert_eq!(
                (config.countdown_chat, config.countdown_broadcast, config.countdowns_were_silent),
                (chat || silent, broadcast, silent)
            );
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn event_dates_are_refreshed_once_and_later_choices_stay() {
        let (dir, target) = settings_in("event-dates");
        let mut saved = serde_json::to_value(Config {
            servers: vec![Server::default()],
            ..Config::default()
        })
        .unwrap();
        saved.as_object_mut().unwrap().remove("event_dates_year");
        saved["servers"][0]["events"][1]["start"] = serde_json::json!([4, 16]);
        saved["servers"][0]["events"][1]["end"] = serde_json::json!([4, 30]);
        fs::write(&target, saved.to_string()).unwrap();
        let mut config = Config::parse(&target).unwrap();
        assert!(config.refresh_event_dates());
        assert_eq!(
            (config.servers[0].events[1].start, config.servers[0].events[1].end),
            ((4, 1), (4, 15))
        );

        // The owner picks the old dates on purpose. The next load leaves them.
        config.servers[0].events[1].start = (4, 16);
        config.servers[0].events[1].end = (4, 30);
        fs::write(&target, serde_json::to_string(&config).unwrap()).unwrap();
        let mut config = Config::parse(&target).unwrap();
        assert!(!config.refresh_event_dates());
        assert_eq!(config.servers[0].events[1].start, (4, 16));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn opening_last_years_settings_moves_untouched_events_and_keeps_that() {
        let (dir, target) = settings_in("event-dates-opened");
        let mut saved = serde_json::to_value(Config {
            servers: vec![Server::default()],
            ..Config::default()
        })
        .unwrap();
        saved.as_object_mut().unwrap().remove("event_dates_year");
        saved["servers"][0]["events"][1]["start"] = serde_json::json!([4, 16]);
        saved["servers"][0]["events"][1]["end"] = serde_json::json!([4, 30]);
        fs::write(&target, saved.to_string()).unwrap();
        let now = chrono::Local::now().naive_local();
        let config = Config::loaded(&target, now, None);
        for config in [config, Config::parse(&target).unwrap()] {
            assert_eq!(config.event_dates_year, events::DATES_YEAR);
            let event = &config.servers[0].events[1];
            assert_eq!((event.start, event.end), ((4, 1), (4, 15)));
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn w1_earlier_settings_never_bring_back_a_due_wipe() {
        let dir = std::env::temp_dir().join(format!("hub-w1-{}", std::process::id()));
        let target = dir.join("config.json");
        let today = chrono::Local::now().date_naive();
        let text = |date: &str| {
            serde_json::to_string(&Config {
                servers: vec![Server {
                    name: "Island".into(),
                    next_wipe: Some(date.into()),
                    ..Server::default()
                }],
                ..Config::default()
            })
            .unwrap()
        };
        let date = |config: &Config| config.servers[0].next_wipe.clone().unwrap();
        for (kept, due) in [(today.to_string(), true), ("2026-01-01".into(), true), ("2099-01-01".into(), false)] {
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            // The settings in use keep theirs, as that wipe hasn't been done yet.
            fs::write(&target, text(&kept)).unwrap();
            let config = Config::opened(&target, at(0));
            assert!(date(&config) == kept && config.skipped_wipes.is_empty() && config.load_problem.is_none());
            let told = |config: &Config| config.load_problem.as_ref().unwrap().contains("wipe of Island");
            // One chosen from the history.
            fs::write(dir.join(STAGED_FILE), text(&kept)).unwrap();
            let config = Config::opened(&target, at(0));
            assert_eq!(
                (date(&config) > today.to_string(), date(&config) != kept, told(&config)),
                (true, due, due),
                "{kept} from the history"
            );
            assert_eq!(config.skipped_wipes, if due { vec![0] } else { vec![] });
            assert!(
                date(&Config::parse(&target).unwrap()) > today.to_string(),
                "{kept} is still in the file, for the next time the app opens"
            );
            // The spare, with the settings file gone and then damaged.
            fs::write(target.with_extension("bak"), text(&kept)).unwrap();
            for damaged in [false, true] {
                if damaged {
                    fs::write(&target, "broken").unwrap();
                } else {
                    let _ = fs::remove_file(&target);
                }
                let config = Config::opened(&target, at(0));
                assert!(date(&config) > today.to_string(), "{kept} from the spare");
                assert_eq!(
                    (date(&config) != kept, told(&config), config.skipped_wipes.len()),
                    (due, due, usize::from(due))
                );
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn low2_a_refused_swap_still_names_the_wipes_it_moved() {
        let (dir, target) = settings_in("low2");
        // A folder where the settings file goes, so the copy can't take its place.
        fs::create_dir_all(target.join("full")).unwrap();
        let today = chrono::Local::now().date_naive();
        fs::write(
            dir.join(STAGED_FILE),
            format!(r#"{{"servers":[{{"name":"Island","next_wipe":"{today}"}}]}}"#),
        )
        .unwrap();
        let note = Config::take_staged(&target, at(0)).unwrap();
        assert!(
            note.contains("couldn't be brought back") && note.contains("wipe of Island"),
            "the next try can't tell it was due: {note}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn w1_a_chosen_copy_whose_due_wipe_cant_be_moved_is_refused() {
        let dir = std::env::temp_dir().join(format!("hub-w1-refused-{}", std::process::id()));
        let target = dir.join("config.json");
        let staged = dir.join(STAGED_FILE);
        let today = chrono::Local::now().date_naive().to_string();
        let text = |port: u16, date: &str, secret: &str| {
            format!(r#"{{"dynamic_port":{port},"curseforge_key":"{secret}","servers":[{{"name":"Island","next_wipe":"{date}"}}]}}"#)
        };
        // A secret saved by another Windows user, which writing the copy again would lose.
        let sealed = "00112233445566778899aabbccddeeff";
        for (secret, date, fails, refused) in [
            ("", today.as_str(), true, true),
            (sealed, today.as_str(), false, true),
            (sealed, "2099-01-01", false, false),
        ] {
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            fs::write(&target, text(1111, "2099-01-01", "")).unwrap();
            let chosen = text(2222, date, secret);
            fs::write(&staged, &chosen).unwrap();
            KEEP_FAILS.with(|failing| failing.set(fails));
            let note = Config::take_staged(&target, at(0)).unwrap();
            KEEP_FAILS.with(|failing| failing.set(false));
            assert_eq!(note.contains("couldn't be brought back"), refused, "{note}");
            let used = fs::read_to_string(&target).unwrap();
            assert_eq!(used.contains("1111"), refused, "{note}");
            assert!(refused || used == chosen, "a copy with unreadable secrets is never written again");
            assert!(!refused || !staged.exists() || fs::read_to_string(&staged).unwrap() == chosen);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn server_backup_keeps_local_paths_and_branch_approval_on_the_original_host() {
        let source = Server {
            folder: "private-source-install".into(),
            backup_dir: "private-source-backup".into(),
            inherited_cluster_dir: "private-source-cluster".into(),
            admin_list_written: "private-source-admins".into(),
            manage_admins: true,
            admins: vec!["private-source-owner".into()],
            admin_link_written: true,
            steam_auto_branch: Some(("private-source-install".into(), "beta".into())),
            ..Server::default()
        };
        let json = source.settings_json().unwrap();
        assert!(!json.contains("private-source"));
        let portable: Server = serde_json::from_str(&json).unwrap();
        assert!(!portable.admin_link_written && portable.admins.is_empty() && !portable.manage_admins);
        assert_eq!(source.with_settings_of(portable.clone()).admins, source.admins);
        let restored = Server::default().with_settings_of(source.clone());
        assert!(restored.admins.is_empty() && !restored.manage_admins);
        assert!(portable.steam_auto_branch.is_none());
        assert_eq!(source.with_settings_of(portable).steam_auto_branch, source.steam_auto_branch);
        // A legacy archive may still have local paths and approval for another server.
        assert!(Server::default().with_settings_of(source).steam_auto_branch.is_none());
    }

    #[test]
    fn server_backup_preserves_only_the_destinations_arkapi_fallback_consent() {
        let opted_in = Server {
            use_server_api: true,
            api_cache_fallback: true,
            ..Server::default()
        };
        let portable: Server = serde_json::from_str(&opted_in.settings_json().unwrap()).unwrap();
        assert!(!portable.api_cache_fallback);
        assert!(opted_in.with_settings_of(portable).api_cache_fallback);
        // A legacy archive can still contain the original profile's opt-in.
        let legacy: Server = serde_json::from_str(&serde_json::to_string(&opted_in).unwrap()).unwrap();
        assert!(legacy.api_cache_fallback);
        let restored = Server::default().with_settings_of(legacy);
        assert!(restored.use_server_api);
        assert!(!restored.api_cache_fallback);
    }

    #[test]
    fn backed_up_settings_leave_out_passwords_and_keep_this_copys_details() {
        let current = Server {
            name: "Here".into(),
            folder: "C:/here".into(),
            rcon_password: "new".into(),
            server_password: "join".into(),
            history: Arc::new(vec![HistoryEntry::default()]),
            port: 7777,
            ..Server::default()
        };
        let old = Server {
            name: "There".into(),
            folder: "C:/there".into(),
            rcon_password: "old".into(),
            server_password: "old".into(),
            port: 7790,
            map: "Aberration_WP".into(),
            ..Server::default()
        };
        let text = old.settings_json().unwrap();
        assert!(!text.contains("\"old\""), "passwords stay out of backups");
        let restored = current.with_settings_of(serde_json::from_str(&text).unwrap());
        assert_eq!((restored.map.as_str(), restored.port), ("Aberration_WP", 7790));
        assert_eq!(
            (
                restored.name.as_str(),
                restored.folder.as_str(),
                restored.rcon_password.as_str(),
                restored.server_password.as_str()
            ),
            ("Here", "C:/here", "new", "join")
        );
        assert_eq!(restored.history.len(), 1);
        // A wipe armed when the backup was made ran long ago, and a restore must not run it again.
        let armed = Server {
            clear_item_traits: true,
            wipe_tinker_exploit: true,
            wipe_tinker_exploit_no_dinos: true,
            ..Server::default()
        };
        let restored = current.with_settings_of(serde_json::from_str(&armed.settings_json().unwrap()).unwrap());
        assert!(!restored.clear_item_traits && !restored.wipe_tinker_exploit && !restored.wipe_tinker_exploit_no_dinos);
        assert!(
            armed.with_settings_of(Server::default()).clear_item_traits,
            "one armed here stays armed"
        );
    }

    #[test]
    fn backups_kept_by_age_run_at_least_hourly() {
        let server = Server {
            backup_minutes: 240,
            advanced_backups: true,
            ..Server::default()
        };
        assert_eq!(server.backup_period(), 60);
        assert_eq!(
            Server {
                advanced_backups: false,
                ..server.clone()
            }
            .backup_period(),
            240
        );
        assert_eq!(
            Server {
                backup_minutes: 5000,
                advanced_backups: false,
                ..server.clone()
            }
            .backup_period(),
            1440
        );
        assert_eq!(
            Server {
                backup_minutes: 1,
                ..server
            }
            .backup_period(),
            15
        );
    }

    #[test]
    fn one_server_still_updates_through_the_cache() {
        let mut config = Config::default();
        assert!(config.servers.len() < 2);
        assert_eq!(
            config.shared_download(),
            Some(config.update_cache()),
            "Smart Copy needs this even with one server"
        );
        config.shared_cache = false;
        assert_eq!(config.shared_download(), None);
    }

    #[test]
    fn tests_stay_away_from_real_settings() {
        assert!(path().starts_with(std::env::temp_dir()));
        assert!(data_dir().starts_with(std::env::temp_dir()));
    }

    fn three_servers() -> Config {
        let named = |name: &str| Server {
            name: name.into(),
            ..Server::default()
        };
        Config {
            servers: vec![named("Cee"), named("alpha"), named("Bee")],
            ..Config::default()
        }
    }

    #[test]
    fn moving_a_tab_keeps_every_server_in_its_place() {
        let mut config = three_servers();
        assert_eq!(config.tab_order(), [0, 1, 2]);
        config.move_tab(2, 0);
        assert_eq!(config.tab_order(), [2, 0, 1]);
        config.move_tab(2, 9);
        assert_eq!(config.tab_order(), [0, 1, 2]);
        assert_eq!(config.servers[0].name, "Cee", "indexes must not change");
    }

    #[test]
    fn equal_positions_fall_back_to_the_folder_name() {
        let mut config = three_servers();
        config.servers[0].folder = "Z".into();
        config.servers[1].folder = "a".into();
        config.servers[2].folder = "M".into();
        assert_eq!(config.tab_order(), [1, 2, 0]);
    }

    #[test]
    fn tabs_sort_by_name_ignoring_case() {
        let mut config = three_servers();
        config.sort_tabs_by_name();
        assert_eq!(config.tab_order(), [1, 2, 0]);
    }

    #[test]
    fn copies_get_unused_names_and_ports() {
        let server = |port, rcon, udp| Server {
            port,
            rcon_port: rcon,
            udp_port: udp,
            ..Server::default()
        };
        let config = Config {
            servers: vec![server(7777, 27020, Some(27015)), server(7779, 27021, Some(27016))],
            ..Config::default()
        };
        let (game, rcon, udp) = config.copy_ports(true);
        assert_eq!(
            (game, rcon, udp),
            (7778, 27022, Some(27017)),
            "the game port above another server's is free in ASA"
        );
        assert_eq!(config.copy_ports(false).2, None, "no data port unless the original has one");
        let taken = ["Ark".to_string(), "ark COPY".to_string()];
        assert_eq!(unused_copy("Ark", &taken), "Ark copy 2");
        assert_eq!(unused_copy("Other", &taken), "Other copy");
        // A data port is never the copy's own console port, nor any server's data port.
        let crowded = Config {
            servers: (0..5).map(|i| server(7777 + i * 2, 1, Some(27015 + i))).collect(),
            ..Config::default()
        };
        let (_, rcon, udp) = crowded.copy_ports(true);
        assert_ne!(udp, Some(rcon));
        assert!(!crowded.servers.iter().any(|s| s.udp_port == udp));
    }

    #[test]
    fn imported_ports_that_clash_are_replaced() {
        let config = Config {
            servers: vec![Server {
                port: 7777,
                rcon_port: 27020,
                udp_port: Some(27015),
                ..Server::default()
            }],
            ..Config::default()
        };
        let mut server = Server {
            port: 7777,
            rcon_port: 27020,
            udp_port: Some(27015),
            ..Server::default()
        };
        config.settle_ports(&mut server);
        assert_eq!((server.port, server.rcon_port, server.udp_port), (7778, 27021, Some(27016)));
        // The console is TCP and the game UDP, so a console port on another server's game port stands.
        let mut on_their_game = Server {
            port: 7776,
            rcon_port: 7777,
            udp_port: Some(27015),
            ..Server::default()
        };
        config.settle_ports(&mut on_their_game);
        assert_eq!(
            (on_their_game.port, on_their_game.rcon_port, on_their_game.udp_port),
            (7776, 7777, Some(27016))
        );
        let mut fine = Server {
            port: 7790,
            rcon_port: 27030,
            udp_port: Some(27040),
            ..Server::default()
        };
        config.settle_ports(&mut fine);
        assert_eq!((fine.port, fine.rcon_port, fine.udp_port), (7790, 27030, Some(27040)));
        let mut top = Server {
            port: u16::MAX,
            rcon_port: 27030,
            ..Server::default()
        };
        config.settle_ports(&mut top);
        assert_eq!(top.port, u16::MAX, "nothing above the top port is needed");
    }

    #[test]
    fn an_import_says_which_ports_moved() {
        let config = Config {
            servers: vec![Server {
                port: 7777,
                rcon_port: 27020,
                udp_port: Some(27015),
                ..Server::default()
            }],
            ..Config::default()
        };
        let mut server = Server {
            name: "Island".into(),
            port: 7777,
            rcon_port: 27020,
            udp_port: Some(27015),
            ..Server::default()
        };
        assert_eq!(
            config.settle_ports(&mut server),
            [
                "Another server already uses game port 7777, so Island gets 7778.",
                "Another server already uses console port 27020, so Island gets 27021.",
                "Another server already uses data port 27015, so Island gets 27016."
            ]
        );
        assert!(config.settle_ports(&mut server).is_empty(), "nothing moves twice");
        // What is in the way isn't always a server.
        let mut alone = Server {
            name: "Bay".into(),
            port: 7790,
            rcon_port: 27030,
            udp_port: Some(7790),
            ..Server::default()
        };
        let config = Config {
            dynamic_port: 27030,
            ..Config::default()
        };
        assert_eq!(
            config.settle_ports(&mut alone),
            [
                "This app's web or live settings page already uses console port 27030, so Bay gets 27020.",
                "Its game port already uses data port 7790, so Bay gets 27015."
            ]
        );
    }

    #[test]
    fn imported_ports_avoid_the_web_and_live_settings_pages() {
        // Both pages are TCP, so they move a console port but not a game or data port.
        let config = Config {
            web_port: 7790,
            dynamic_port: 27030,
            ..Config::default()
        };
        let mut server = Server {
            port: 7790,
            rcon_port: 27030,
            udp_port: Some(27040),
            ..Server::default()
        };
        config.settle_ports(&mut server);
        assert_eq!((server.port, server.rcon_port, server.udp_port), (7790, 27020, Some(27040)));
        let mut on_web = Server {
            port: 7791,
            rcon_port: 7790,
            ..Server::default()
        };
        config.settle_ports(&mut on_web);
        assert_eq!((on_web.port, on_web.rcon_port), (7791, 27020));
        let on_game_port = Config {
            web_port: 7777,
            dynamic_port: 27020,
            ..Config::default()
        };
        assert_eq!(on_game_port.free_ports(), (7777, 27021));
        assert_eq!(on_game_port.copy_ports(true).2, Some(27015));
        assert!(!on_game_port.server_uses_port(7777));
        let console_on_it = Config {
            servers: vec![Server {
                port: 7000,
                rcon_port: 7777,
                ..Server::default()
            }],
            ..Config::default()
        };
        assert!(console_on_it.server_uses_port(7777), "a console port is TCP, as the pages are");
        assert!(!console_on_it.server_uses_port(7000), "a game port is UDP");
    }

    #[test]
    fn fix_ports_keeps_off_the_apps_own_ports() {
        let config = Config {
            web_port: 27020,
            dynamic_port: 27021,
            servers: vec![
                Server {
                    udp_port: Some(27015),
                    ..Server::default()
                },
                Server {
                    port: 7777,
                    rcon_port: 27022,
                    udp_port: Some(27016),
                    ..Server::default()
                },
            ],
            ..Config::default()
        };
        let (game, rcon, udp) = config.new_ports_for(0, &[], &[]);
        assert_eq!(
            (game, rcon, udp),
            (7778, 27023, Some(27015)),
            "clear of the other server and of both pages; its own ports are free to reuse"
        );
        assert_eq!(
            config.new_ports_for(0, &[(true, 27023), (false, 7778)], &[]),
            (7779, 27024, Some(27015)),
            "and of ports running servers still hold"
        );
        assert_eq!(config.new_ports_for(1, &[], &[]).2, Some(27016), "a data port only when it has one");
        let fixed = Config {
            servers: vec![
                Server {
                    port: game,
                    rcon_port: rcon,
                    udp_port: udp,
                    ..config.servers[0].clone()
                },
                config.servers[1].clone(),
            ],
            ..config.clone()
        };
        assert!(!crate::checks::clash(&fixed.servers[0], &fixed.servers[1]));
        assert!(crate::checks::app_listener(&fixed, &crate::launch::effective(&fixed.servers[0])).is_none());
    }

    #[test]
    fn an_import_on_another_address_keeps_its_ports() {
        let on = |ip: &str, port, rcon_port| Server {
            multihome_ip: ip.into(),
            port,
            rcon_port,
            udp_port: Some(27015),
            ..Server::default()
        };
        let config = Config {
            servers: vec![on("10.0.0.5", 7777, 27020)],
            ..Config::default()
        };
        let mut other_address = on("10.0.0.6", 7777, 27020);
        config.settle_ports(&mut other_address);
        assert_eq!(
            (other_address.port, other_address.rcon_port, other_address.udp_port),
            (7777, 27020, Some(27015)),
            "separate addresses can share ports"
        );
        // Every address overlaps each single one, so these still move.
        for ip in ["", "10.0.0.5"] {
            let mut overlapping = on(ip, 7777, 27020);
            config.settle_ports(&mut overlapping);
            assert_eq!(
                (overlapping.port, overlapping.rcon_port, overlapping.udp_port),
                (7778, 27021, Some(27016)),
                "on {ip:?}"
            );
            let both = Config {
                servers: vec![config.servers[0].clone(), overlapping],
                ..Config::default()
            };
            assert!(!crate::checks::clash(&both.servers[0], &both.servers[1]));
        }
        // An address set only in the launch options counts the same.
        let launched = Config {
            servers: vec![Server {
                extra_args: "-MultiHome=10.0.0.5".into(),
                ..on("", 7777, 27020)
            }],
            ..Config::default()
        };
        let mut elsewhere = on("10.0.0.6", 7777, 27020);
        launched.settle_ports(&mut elsewhere);
        assert_eq!((elsewhere.port, elsewhere.rcon_port), (7777, 27020));
        // This app's pages listen on 127.0.0.1, or the web page on every address for other devices.
        let pages = |web_lan| Config {
            dynamic_port: 8765,
            web_port: 8766,
            web_lan,
            ..Config::default()
        };
        let settled = |config: &Config, ip: &str, rcon_port| {
            let mut server = on(ip, 7790, rcon_port);
            config.settle_ports(&mut server);
            server.rcon_port
        };
        assert_eq!(
            settled(&pages(false), "10.0.0.6", 8765),
            8765,
            "the live settings page isn't on that address"
        );
        assert_eq!(
            settled(&pages(false), "10.0.0.6", 8766),
            8766,
            "nor is the web page, for this PC alone"
        );
        assert_eq!(
            settled(&pages(true), "10.0.0.6", 8766),
            27020,
            "the web page for other devices is on every address"
        );
        assert_eq!(
            settled(&pages(false), "", 8765),
            27020,
            "a console on every address lands on 127.0.0.1 too"
        );
        assert_eq!(settled(&pages(false), "127.0.0.1", 8766), 27020);
    }

    #[test]
    fn servers_on_consecutive_game_ports_keep_them() {
        let config = Config {
            servers: vec![Server {
                port: 27509,
                rcon_port: 27519,
                ..Server::default()
            }],
            ..Config::default()
        };
        let mut next = Server {
            port: 27510,
            rcon_port: 27520,
            ..Server::default()
        };
        config.settle_ports(&mut next);
        assert_eq!((next.port, next.rcon_port), (27510, 27520));
    }

    #[test]
    fn a_new_game_port_may_be_another_servers_console_port() {
        // Game ports are UDP and console ports TCP, so finding a free one of each looks only at its own kind.
        let config = Config {
            servers: vec![Server {
                port: 7777,
                rcon_port: 7778,
                udp_port: Some(27020),
                ..Server::default()
            }],
            web_port: 7779,
            ..Config::default()
        };
        assert_eq!(
            config.free_ports(),
            (7778, 27020),
            "game 7778 beside a console on 7778; console 27020 beside a data port on 27020"
        );
        assert_eq!(config.copy_ports(false).0, 7778);
        assert_eq!(
            config.new_ports_for(1, &[(true, 7778)], &[]).0,
            7778,
            "a running console holds TCP only"
        );
        assert_eq!(
            config.free_udp_port(&[(true, 27015)]),
            27015,
            "nor does a TCP port stop a data port"
        );
    }

    #[test]
    fn a_game_port_on_another_servers_console_port_is_kept() {
        let config = Config {
            servers: vec![Server {
                port: 27509,
                rcon_port: 27510,
                ..Server::default()
            }],
            ..Config::default()
        };
        let mut game_on_console = Server {
            port: 27510,
            rcon_port: 27520,
            ..Server::default()
        };
        config.settle_ports(&mut game_on_console);
        assert_eq!((game_on_console.port, game_on_console.rcon_port), (27510, 27520));
        let mut both = config.clone();
        both.servers.push(game_on_console);
        assert_eq!((both.servers[0].port, both.servers[0].rcon_port), (27509, 27510));
        assert!(!crate::checks::clash(&both.servers[0], &both.servers[1]));
        // Console ports stay unique among console ports.
        let mut console_on_console = Server {
            port: 27530,
            rcon_port: 27510,
            ..Server::default()
        };
        config.settle_ports(&mut console_on_console);
        assert_eq!(console_on_console.port, 27530);
        assert_ne!(console_on_console.rcon_port, 27510);
    }

    #[test]
    fn an_imported_cluster_on_consecutive_ports_keeps_every_port() {
        // The imported cluster ran on 27501-27510; it comes in one server at a time, as `Engine::adopt` does.
        for console_offset in [9, 10] {
            let mut config = Config::default();
            for port in 27501..=27510u16 {
                let mut server = Server {
                    port,
                    rcon_port: port + console_offset,
                    ..Server::default()
                };
                config.settle_ports(&mut server);
                assert_eq!(
                    (server.port, server.rcon_port),
                    (port, port + console_offset),
                    "console ports from {}",
                    27501 + console_offset
                );
                config.servers.push(server);
            }
            let servers = &config.servers;
            assert!(servers
                .iter()
                .enumerate()
                .all(|(i, a)| servers.iter().skip(i + 1).all(|b| !crate::checks::clash(a, b))));
        }
    }

    #[test]
    fn free_ports_skip_ports_set_in_launch_options() {
        let config = Config {
            servers: vec![Server {
                port: 7790,
                rcon_port: 27030,
                extra_args: "?Port=7777?RCONPort=27020 -UDPSocketPort=27015".into(),
                ..Server::default()
            }],
            ..Config::default()
        };
        assert_eq!(config.free_ports(), (7778, 27021));
        assert_eq!(config.free_udp_port(&[]), 27016);
        let mut imported = Server {
            port: 7777,
            rcon_port: 27020,
            udp_port: Some(27015),
            ..Server::default()
        };
        config.settle_ports(&mut imported);
        assert_eq!((imported.port, imported.rcon_port, imported.udp_port), (7778, 27021, Some(27016)));
        // A running server keeps the ports it was started on until it restarts, whatever its settings say now.
        assert_eq!(
            config.copy_ports_besides(true, &[(false, 7778), (true, 27021), (false, 27016)]),
            (7779, 27022, Some(27017))
        );
    }

    #[test]
    fn free_ports_skip_taken_ones() {
        let mut config = Config::default();
        assert_eq!(config.free_ports(), (7777, 27020));
        config.servers.push(Server::default());
        assert_eq!(config.free_ports(), (7778, 27021));
    }

    #[test]
    fn history_tracks_sessions_and_moves_to_the_front() {
        let mut s = Server::default();
        s.remember_player("Rex", "1", true);
        s.remember_player("Ann", "2", true);
        s.remember_player("Rex Two", "1", true);
        assert_eq!(s.history[0].name, "Rex Two");
        assert_eq!(s.history[0].sessions, 2);
        assert_eq!(s.history.len(), 2);
    }

    #[test]
    fn epic_lookups_work_without_setup_and_preserve_custom_details() {
        let blank: Config = serde_json::from_str("{}").unwrap();
        let old: Config = serde_json::from_str(r#"{"eos_client_id":"","eos_client_secret":"","eos_deployment":""}"#).unwrap();
        let public = crate::eos::Keys::default();
        assert!(blank.eos_keys() == Some(public.clone()));
        assert!(old.eos_keys() == Some(public.clone()));
        let mut config = Config {
            eos_client_id: " custom ".into(),
            eos_client_secret: " secret ".into(),
            eos_deployment: " deployment ".into(),
            ..Config::default()
        };
        assert!(
            config.eos_keys()
                == Some(crate::eos::Keys {
                    client: "custom".into(),
                    secret: "secret".into(),
                    deployment: "deployment".into()
                })
        );
        config.eos_client_secret.clear();
        assert!(config.eos_keys().is_none(), "never mix a partial override with the public client");
        config.eos_client_id = " ".into();
        config.eos_deployment = " ".into();
        assert!(
            config.eos_keys() == Some(public),
            "clearing overrides restores the built-in connection"
        );
    }

    #[test]
    fn passwords_are_long_and_different() {
        assert_eq!(random_password().len(), 16);
        assert_eq!(new_id().len(), 16);
        assert_ne!(random_password(), random_password());
    }

    #[test]
    fn every_server_gets_its_own_lasting_address() {
        let mut config = Config {
            servers: vec![
                Server::default(),
                Server {
                    endpoint: "same".into(),
                    ..Server::default()
                },
                Server {
                    endpoint: "same".into(),
                    ..Server::default()
                },
            ],
            ..Config::default()
        };
        assert!(config.fix_endpoints());
        assert_eq!(config.servers[1].endpoint, "same", "the first keeps it");
        assert!(!config.servers[0].endpoint.is_empty() && config.servers[2].endpoint != "same");
        assert!(!config.fix_endpoints(), "nothing left to do");
        assert_eq!(config.find_endpoint("same"), Some(1));
        assert_eq!(config.find_endpoint("2"), Some(2), "an older address still works");
        assert_eq!(config.find_endpoint("3"), None);
        config.servers.remove(0);
        assert_eq!(config.find_endpoint("same"), Some(0), "it follows the server when the list changes");
    }

    #[test]
    fn linked_profiles_follow_a_shared_profile_and_keep_it_when_it_goes() {
        let mut config = Config::default();
        config.shared_profiles.push(SharedProfile {
            id: "a".into(),
            name: "Double".into(),
            ini: "XPMultiplier=x2".into(),
            tuning: "{}".into(),
        });
        let linked = DynamicProfile {
            name: "Weekend".into(),
            ini: "old".into(),
            shared: "a".into(),
            ..DynamicProfile::default()
        };
        let own = DynamicProfile {
            name: "Own".into(),
            ini: "mine".into(),
            ..DynamicProfile::default()
        };
        config.servers.push(Server {
            name: "One".into(),
            dynamic_profiles: vec![linked.clone(), own],
            ..Server::default()
        });
        config.servers.push(Server {
            name: "Two".into(),
            dynamic_profiles: vec![linked],
            ..Server::default()
        });
        config.sync_shared();
        assert_eq!(config.servers[1].dynamic_profiles[0].ini, "XPMultiplier=x2");
        assert_eq!(config.servers[0].dynamic_profiles[0].tuning, "{}");
        assert_eq!(
            config.servers[0].dynamic_profiles[1].ini, "mine",
            "unlinked profiles aren't touched"
        );
        assert_eq!(config.shared_uses("a"), ["Weekend on One", "Weekend on Two"]);
        config.shared_profiles[0].ini = "XPMultiplier=x3".into();
        config.sync_shared();
        assert_eq!(config.servers[0].dynamic_profiles[0].ini, "XPMultiplier=x3");
        config.remove_shared("a");
        assert!(config.shared_profiles.is_empty() && config.shared_uses("a").is_empty());
        assert_eq!(
            config.servers[0].dynamic_profiles[0].ini, "XPMultiplier=x3",
            "the rates stay as its own"
        );
        assert!(config.servers[0].dynamic_profiles[0].shared.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn waiting_files_saved_as_plain_text_load_and_are_encrypted_on_the_next_save() {
        let old = r#"{"pending_files":[["GameUserSettings.ini","[ServerSettings]\nSpectatorPassword=watch\n"]]}"#;
        let mut server: Server = serde_json::from_str(old).unwrap();
        // A blank is only unambiguous when it is protected by the new tagged format.
        server.pending_files.push(["Game.ini".into(), String::new()]);
        let plain = [
            [
                "GameUserSettings.ini".to_string(),
                "[ServerSettings]\nSpectatorPassword=watch\n".to_string(),
            ],
            ["Game.ini".to_string(), String::new()],
        ];
        assert_eq!(server.pending_files, plain);
        let saved = serde_json::to_string(&server).unwrap();
        assert!(saved.contains("dpapi_v1"));
        assert!(!saved.contains("watch"));
        assert_eq!(serde_json::from_str::<Server>(&saved).unwrap().pending_files, plain);
    }

    #[cfg(windows)]
    #[test]
    fn malformed_legacy_and_tagged_waiting_files_quarantine_the_original_batch() {
        let (dir, target) = settings_in("queue-quarantine");
        let good = crate::secure::seal("[ServerSettings]\nSpectatorPassword=fixture\n").unwrap();
        let valid = serde_json::json!({"pending_files": [["Game.ini", good.clone()]]});
        assert_eq!(
            serde_json::from_value::<Server>(valid).unwrap().pending_files[0][1],
            "[ServerSettings]\nSpectatorPassword=fixture\n"
        );
        let plain = "A1=0a\r\n; legacy sectionless configuration\r\n+Levels(0)=12\r\n";
        let valid = serde_json::json!({"pending_files": [["Game.ini", plain]]});
        assert_eq!(serde_json::from_value::<Server>(valid).unwrap().pending_files[0][1], plain);
        let broken = format!("{}x", &good[..good.len() - 2]);
        let replaced_digit = format!("{}={}", &good[..10], &good[11..]);
        let inserted_equals = format!("{}={}", &good[..10], &good[10..]);
        for damaged in [
            serde_json::json!(&good[..good.len() - 1]),
            serde_json::json!(broken),
            serde_json::json!(replaced_digit),
            serde_json::json!(inserted_equals),
            serde_json::json!({"dpapi_v1": ""}),
            serde_json::json!(7),
        ] {
            let raw = serde_json::to_vec(
                &serde_json::json!({"servers":[{"pending_files":[["Game.ini", "[A]\nK=2"], ["GameUserSettings.ini", damaged]]}]}),
            )
            .unwrap();
            fs::write(&target, &raw).unwrap();
            let held = Config::read(&target);
            assert!(!held.no_save && held.recovery.is_none() && held.load_problem.is_some() && held.servers.len() == 1);
            assert_eq!(
                held.servers[0].pending_files,
                [["Game.ini".to_string(), "[A]\nK=2".to_string()]],
                "only the bad row goes"
            );
            assert_eq!(fs::read(&target).unwrap(), raw);
            assert!(fs::read_dir(&dir).unwrap().flatten().any(|e| {
                e.file_name().to_string_lossy().starts_with("config.unreadable-") && fs::read(e.path()).is_ok_and(|bytes| bytes == raw)
            }));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_queued_password_never_replaces_a_sealed_or_a_newer_one() {
        let queued = || {
            vec![[
                "GameUserSettings.ini".to_string(),
                "ServerSettings".to_string(),
                "ServerAdminPassword".to_string(),
                "queued".to_string(),
            ]]
        };
        let sealed = |stand_in: Option<&str>| KeptSecret {
            field: "rcon_password",
            raw: serde_json::json!("sealed"),
            stand_in: stand_in.map(str::to_string),
        };
        for kept in [sealed(None), sealed(Some("own"))] {
            let current = kept.stand_in.clone().unwrap_or_default();
            let mut server = Server {
                rcon_password: current.clone(),
                kept: vec![kept.clone()],
                pending_ini: queued(),
                ..Server::default()
            };
            server.fix_live_settings();
            assert_eq!(
                (server.rcon_password.as_str(), server.kept.as_slice()),
                (current.as_str(), [kept.clone()].as_slice()),
                "what is sealed still goes back"
            );
            server.take_queued_passwords(&format!("[ServerSettings]\nServerAdminPassword={current}\n"));
            assert_eq!(
                (server.rcon_password.as_str(), server.kept.as_slice()),
                (current.as_str(), [kept].as_slice())
            );
        }
        // The game's file has what the last start wrote, so a profile that differs from it was set since.
        let mut server = Server {
            rcon_password: "typed since".into(),
            pending_ini: queued(),
            ..Server::default()
        };
        server.take_queued_passwords("[ServerSettings]\nServerAdminPassword=at the last start\n");
        assert_eq!(server.rcon_password, "typed since");
        assert!(server.pending_ini.is_empty());
        // Nothing to tell by.
        let mut server = Server {
            rcon_password: "current".into(),
            pending_ini: queued(),
            ..Server::default()
        };
        server.take_queued_passwords("");
        assert_eq!(server.rcon_password, "current");
    }

    #[test]
    fn a_queued_password_left_out_is_told_to_the_bell() {
        let queued = vec![[
            "GameUserSettings.ini".to_string(),
            "ServerSettings".to_string(),
            "ServerAdminPassword".to_string(),
            "queued".to_string(),
        ]];
        let folder = std::env::temp_dir()
            .join(format!("hub-queued-{}", new_id()))
            .to_string_lossy()
            .into_owned();
        let mut config = Config {
            servers: vec![Server {
                name: "Island".into(),
                folder,
                rcon_password: "current".into(),
                pending_ini: queued,
                ..Server::default()
            }],
            ..Config::default()
        };
        assert!(config.take_queued_passwords());
        assert_eq!(config.servers[0].rcon_password, "current");
        assert!(config.lost_secrets, "the flag the window turns into a bell entry");
        assert!(
            config
                .load_problem
                .as_ref()
                .is_some_and(|note| note.contains("Island") && note.contains("admin password") && !note.contains("queued")),
            "{:?}",
            config.load_problem
        );
    }

    #[test]
    fn a_password_edit_queued_by_an_older_version_is_not_lost() {
        let entry = |key: &str, value: &str| {
            [
                "GameUserSettings.ini".to_string(),
                "ServerSettings".to_string(),
                key.to_string(),
                value.to_string(),
            ]
        };
        let mut server = Server {
            rcon_password: "before".into(),
            server_password: "join".into(),
            ..Server::default()
        };
        server.pending_ini = vec![
            entry("ServerAdminPassword", "first"),
            entry("XPMultiplier", "2"),
            entry("serveradminpassword", "\"typed\""),
            entry("ServerPassword", " "),
        ];
        let written = "[ServerSettings]\r\nServerAdminPassword=before\r\nServerPassword=join\r\n";
        assert_eq!(server.take_queued_passwords(written), (true, vec![JOIN_PASSWORD]));
        assert_eq!(server.rcon_password, "typed", "the last one queued");
        assert_eq!(server.server_password, "join", "an empty one never opens a server to everyone");
        assert_eq!(server.pending_ini, [entry("XPMultiplier", "2")]);
        assert_eq!(server.take_queued_passwords(written), (false, vec![]));
    }

    #[test]
    fn queued_credential_keys_have_a_canonical_identity_in_config_and_undo_notes() {
        let raw = serde_json::json!([["GameUserSettings.ini", "  sErVeRsEtTiNgS\t", "\tSERVERADMINPASSWORD ", "fixture"]]);
        let expected = serde_json::json!([["GameUserSettings.ini", "ServerSettings", "ServerAdminPassword", "fixture"]]);
        let profile: Server = serde_json::from_value(serde_json::json!({"pending_ini": raw.clone()})).unwrap();
        assert_eq!(serde_json::to_value(&profile.pending_ini).unwrap(), expected);
        let legacy_note: QueuedEdits = serde_json::from_value(serde_json::json!({"ini": raw.clone(), "files": []})).unwrap();
        assert_eq!(legacy_note.ini, profile.pending_ini);
        let new_note = QueuedEdits {
            ini: serde_json::from_value(raw).unwrap(),
            ..Default::default()
        };
        assert_eq!(serde_json::to_value(new_note).unwrap()["ini"], expected);
    }

    #[test]
    fn normal_deserialization_accepts_only_the_two_game_ini_names() {
        let _ = crate::secure::take_unreadable();
        for bad in ["..\\Game.ini", "Launcher.ini", "Game.ini:stream", "Game.ini."] {
            let whole = serde_json::json!({"pending_files":[["Game.ini","[A]"],[bad,"[A]"]]});
            let entry = serde_json::json!({"pending_ini":[["Game.ini","A","K","V"],[bad,"A","K","V"]]});
            assert_eq!(
                serde_json::from_value::<Server>(whole).unwrap().pending_files,
                [["Game.ini".to_string(), "[A]".to_string()]]
            );
            assert!(crate::secure::take_unreadable());
            assert_eq!(serde_json::from_value::<Server>(entry).unwrap().pending_ini.len(), 1);
            assert!(crate::secure::take_unreadable());
        }
    }

    #[test]
    fn portable_restore_keeps_the_installed_rollback_marker() {
        let current = Server {
            rollback_manifest: "installed-manifest".into(),
            ..Server::default()
        };
        let old_backup = Server {
            rollback_manifest: "some-other-manifest".into(),
            ..Server::default()
        };
        let portable = current.settings_json().unwrap();
        assert!(!portable.contains("installed-manifest"));
        assert_eq!(current.with_settings_of(old_backup).rollback_manifest, "installed-manifest");
    }

    #[cfg(windows)]
    #[test]
    fn legacy_profile_passwords_and_queued_values_are_protected_in_spare_and_history() {
        let (dir, target) = settings_in("secret-migration");
        let legacy = br#"{"servers":[{"rcon_password":"admin-fixture","server_password":"join-fixture","pending_ini":[["GameUserSettings.ini","ServerSettings","SpectatorPassword","spectator-fixture"]]}],"future_settings":{"keep":true}}"#;
        fs::write(&target, legacy).unwrap();
        let config = Config::read(&target);
        assert_eq!(config.servers[0].server_password, "join-fixture");
        assert_eq!(config.save_at(&target, MAX_SETTINGS).unwrap(), SaveOutcome::Persisted);
        let history = copies_in(&dir.join(COPIES_FOLDER));
        for file in [&target, &target.with_extension("bak"), &history[0].0] {
            let text = fs::read_to_string(file).unwrap();
            assert!(text.contains("dpapi_v1"));
            assert!(!text.contains("fixture"));
            let back = Config::parse(file).unwrap();
            assert_eq!(back.servers[0].rcon_password, "admin-fixture");
            assert_eq!(back.servers[0].pending_ini[0][3], "spectator-fixture");
        }
        assert!(fs::read_to_string(target.with_extension("bak"))
            .unwrap()
            .contains("future_settings"));
        fs::remove_dir_all(dir).unwrap();
    }

    /// `json` with every sealed secret (a long run of hex digits in quotes) written as `<sealed>`. DPAPI output
    /// differs per Windows user and per call, so that one value can't be pinned; its place, its tag and the
    /// bytes around it are. A secret that stopped being sealed would show here as plain text.
    fn golden_unsealed(json: &str) -> String {
        let mut out = String::new();
        let (mut inside, mut escaped, mut text) = (false, false, String::new());
        for c in json.chars() {
            if !inside {
                out.push(c);
                inside = c == '"';
            } else if escaped {
                (escaped, text) = (false, text + &c.to_string());
            } else if c == '\\' {
                (escaped, text) = (true, text + "\\");
            } else if c == '"' {
                let sealed = text.len() >= 32 && text.bytes().all(|b| b.is_ascii_hexdigit());
                out.push_str(if sealed { "<sealed>" } else { &text });
                out.push('"');
                (inside, text) = (false, String::new());
            } else {
                text.push(c);
            }
        }
        out
    }

    /// Reads `old` as a settings file, lets `fill` put in what a file can't hold in plain text, saves it as the app
    /// does and returns the bytes written, with secrets normalised.
    fn golden_saved(name: &str, old: &str, fill: impl FnOnce(&mut Config)) -> String {
        let (dir, to) = settings_in(&format!("golden-{name}"));
        let from = dir.join("old.json");
        fs::write(&from, old).unwrap();
        let mut config = Config::parse(&from).expect("the fixture settings load");
        fill(&mut config);
        assert_eq!(config.save_at(&to, MAX_SETTINGS).unwrap(), SaveOutcome::Persisted);
        let bytes = fs::read(&to).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert!(
            !bytes.contains(&b'\r') && !bytes.starts_with(&[0xEF, 0xBB, 0xBF]),
            "the file is written with plain line feeds and no byte order mark"
        );
        let saved = golden_unsealed(&String::from_utf8(bytes).unwrap());
        assert!(!saved.contains("fixture-"), "no fixture secret may be written as plain text");
        saved
    }

    /// Compares with a stored file, which a checkout may have given Windows line ends.
    fn assert_golden(saved: &str, golden: &str, file: &str) {
        let golden = golden.replace("\r\n", "\n").replace("<settings-version>", SETTINGS_VERSION);
        assert!(
            saved == golden.trim_end_matches('\n'),
            "the saved settings differ from src/{file}; a deliberate change updates that file in its own commit, with its reason"
        );
    }

    /// A populated settings file as an older version could have left it (secrets in plain text, many fields absent)
    /// loaded and saved: the field order, every default filled in, the sealing and the layout of the bytes.
    #[cfg(windows)]
    #[test]
    fn golden_config_json_saved_bytes() {
        let old = r#"{
            "servers": [
                {"name": "Alpha", "folder": "C:\\ASA\\Servers\\Alpha", "map": "TheIsland_WP", "port": 7777, "rcon_port": 27020,
                 "rcon_password": "fixture-admin", "server_password": "fixture-join", "max_players": 40, "battleye": true,
                 "mods": [731604991, 928708], "disabled_mods": [928708], "passive_mods": [731604991], "cluster_id": "main", "cluster_dir": "D:\\ASA Clusters",
                 "extra_args": "?AltSaveDirectoryName=Save1 -foo=bar", "webhook_url": "https://discord.example/api/webhooks/0/fixture",
                 "restart_enabled": true, "restart_time": "04:30", "backup_dir": "E:\\Backups\\Alpha",
                 "pending_ini": [["GameUserSettings.ini", "ServerSettings", "XPMultiplier", "2"]]},
                {"name": "Beta", "folder": "C:\\ASA\\Servers\\Beta", "port": 7787, "rcon_port": 27030, "udp_port": 7788, "multihome_ip": "192.168.1.50",
                 "use_server_api": true, "schedule_events": true, "force_respawn_dinos": true, "dynamic_enabled": true, "map_mod": 1005400, "custom_map": true}
            ],
            "steamcmd_path": "C:\\SteamCMD\\steamcmd.exe", "servers_folder": "C:\\ASA\\Servers", "status_channel": "123",
            "bot_permissions": {"restart": {"roles": ["admins"], "users": ["42"]}},
            "window_size": [1280.0, 800.0], "window_maximized": true, "last_server": "Alpha",
            "hooks": [{"name": "Ops", "url": "https://discord.example/api/webhooks/1/fixture"}],
            "rcon_profiles": [{"name": "Remote", "host": "10.0.0.5", "port": 27020}],
            "rcon_commands": ["saveworld"], "web_port": 8080, "web_user": "admin", "favourite_mods": [731604991],
            "one_start_at_a_time": false, "start_memory_gib": 0,
            "mod_searches": [{"term": "structures", "sort": 1, "results": 20}], "mod_page_size": 50,
            "api_keys": [{"description": "Bot", "created": 1700000000, "last_used": 0}],
            "future_settings": {"ignored": true}
        }"#;
        let saved = golden_saved("saved", old, |config| {
            config.curseforge_key = "fixture-curseforge".into();
            config.discord_token = "fixture-discord".into();
            config.web_password = "fixture-web".into();
            config.eos_client_secret = "fixture-eos".into();
            config.rcon_profiles[0].password = "fixture-remote".into();
            config.api_keys[0].key = "fixture-key".into();
        });
        assert_golden(&saved, include_str!("golden/config_populated.json"), "golden/config_populated.json");
    }

    #[test]
    fn only_a_new_desktop_install_opts_in_to_the_official_update_feed() {
        let (dir, target) = settings_in("new-update-feed");
        let fresh = Config::read(&target);
        assert_eq!(fresh.update_project, if cfg!(feature = "desktop") { UPDATE_PROJECT } else { "" });
        assert_eq!(
            fresh.update_test_releases,
            cfg!(feature = "desktop") && !env!("CARGO_PKG_VERSION_PRE").is_empty()
        );
        for (data, expected) in [
            (r#"{}"#, ""),
            (r#"{"update_project":""}"#, ""),
            (r#"{"update_project":"other/hub"}"#, "other/hub"),
        ] {
            fs::write(&target, data).unwrap();
            let loaded = Config::read(&target);
            assert_eq!(loaded.update_project, expected);
            assert!(!loaded.update_test_releases);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// An old file that knows three fields: what every other setting becomes, which is what a refactor of
    /// the serde defaults would change without any test noticing.
    #[test]
    fn golden_config_json_defaults_of_an_old_settings_file() {
        let old = r#"{"servers": [{"name": "Old", "folder": "C:\\ASA\\Old", "port": 7800}]}"#;
        let config: Config = serde_json::from_str(old).unwrap();
        assert!(!config.cli_enabled && !config.cli_allow_risky);
        assert!(config.one_start_at_a_time);
        assert_eq!(config.max_parallel_starts, MAX_PARALLEL_STARTS);
        assert_eq!(config.start_memory_gib, 4);
        assert_eq!(config.servers[0].tool_access, 0);
        let saved = golden_saved("defaults", old, |_| {});
        assert_golden(&saved, include_str!("golden/config_old_file.json"), "golden/config_old_file.json");
    }

    /// A saved profile fixture covers two servers with pending edits. It was loaded
    /// and saved with `Config::read`, `fix_endpoints` and `fix_live_settings`. Its three sealed values are
    /// stored as `<sealed>` and sealed again here, for this Windows user, using DPAPI.
    /// The copied profile loads, keeps its server and live profile ids and pending edits, and comes back the same
    /// after a save and a fresh load, as after a Hub restart.
    #[cfg(windows)]
    #[test]
    fn a_legacy_settings_file_keeps_its_ids_and_pending_edits_across_a_restart() {
        let game = "[/script/shootergame.shootergamemode]\nBabyMatureSpeedMultiplier=10\n";
        let mut text = include_str!("golden/config_legacy.json").replace("\r\n", "\n");
        for plain in [game, "2", "0.5"] {
            let sealed = crate::secure::seal(plain).expect("DPAPI seals for this user");
            text = text.replacen("<sealed>", &sealed, 1);
        }
        assert!(!text.contains("<sealed>"));
        let (dir, target) = settings_in("fixture-0-1-3");
        fs::write(&target, &text).unwrap();
        let check = |config: &Config, when: &str| {
            assert!(
                config.load_problem.is_none() && config.recovery.is_none() && !config.no_save,
                "{when}: loads cleanly"
            );
            let ids: Vec<&str> = config.servers.iter().map(|s| s.endpoint.as_str()).collect();
            assert_eq!(ids, ["ae255ac95a9d041e", "97f97d9c8f7cc134"], "{when}: server ids");
            assert_eq!(
                config.servers[0].dynamic_profiles[0].id, "44f298c6c468c5f0",
                "{when}: live profile id"
            );
            let ini = |f: &str, s: &str, k: &str, v: &str| [f.to_string(), s.to_string(), k.to_string(), v.to_string()];
            assert_eq!(
                config.servers[0].pending_ini,
                [
                    ini("GameUserSettings.ini", "ServerSettings", "XPMultiplier", "2"),
                    ini("Game.ini", "/script/shootergame.shootergamemode", "MatingIntervalMultiplier", "0.5"),
                ],
                "{when}: pending INI edits"
            );
            assert_eq!(
                config.servers[0].pending_files,
                [["Game.ini".to_string(), game.to_string()]],
                "{when}: pending file"
            );
            assert!(config.servers[1].pending_ini.is_empty() && config.servers[1].pending_files.is_empty());
        };
        let mut config = Config::read(&target);
        check(&config, "on initial load");
        assert!(!config.fix_endpoints(), "no server gets a new id");
        assert!(
            config.servers.iter_mut().all(|s| !s.fix_live_settings()),
            "no live profile gets a new id"
        );
        let snapshot = dir.join(COPIES_FOLDER).join(version_snapshot("legacy"));
        assert!(!snapshot.exists());
        assert_eq!(config.save_at(&target, MAX_SETTINGS).unwrap(), SaveOutcome::Persisted);
        assert_eq!(fs::read(&snapshot).unwrap(), text.as_bytes());
        assert_eq!(saved_json(&target)["settings_last_writer"], SETTINGS_VERSION);
        check(&Config::read(&target), "saved and loaded again");
        crate::engine::lock(&SETTINGS_WRITES).remove(&target);
        assert_eq!(config.save_at(&target, MAX_SETTINGS).unwrap(), SaveOutcome::Persisted);
        assert_eq!(
            fs::read(&snapshot).unwrap(),
            text.as_bytes(),
            "the second save keeps the first snapshot"
        );
        fs::copy(&snapshot, &target).unwrap();
        check(&Config::read(&target), "original snapshot restored");

        // The old release drops any writer field when it saves settings again.
        let mut downgraded = saved_json(&target);
        downgraded["window_maximized"] = serde_json::json!(true);
        let downgraded = serde_json::to_vec(&downgraded).unwrap();
        fs::write(&target, &downgraded).unwrap();
        assert_eq!(
            Config::read(&target).save_at(&target, MAX_SETTINGS).unwrap(),
            SaveOutcome::Persisted
        );
        assert_eq!(fs::read(&snapshot).unwrap(), downgraded);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_version_snapshot_blocks_the_settings_save() {
        let (dir, target) = settings_in("version-snapshot-fails");
        let original = b"{\"dynamic_port\": 1234}\n";
        fs::write(&target, original).unwrap();
        fs::write(dir.join(COPIES_FOLDER), b"not a directory").unwrap();

        let error = Config::default().save_at(&target, MAX_SETTINGS).unwrap_err();
        assert!(error.to_string().contains("verified settings snapshot"), "{error}");
        assert_eq!(fs::read(&target).unwrap(), original);
        assert!(!target.with_extension("bak").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_second_upgrade_keeps_the_first_versions_snapshot() {
        let (dir, target) = settings_in("version-snapshot-chain");
        let legacy = b"{\"dynamic_port\": 1234}\n";
        fs::write(&target, legacy).unwrap();
        assert_eq!(
            Config::read(&target).save_at(&target, MAX_SETTINGS).unwrap(),
            SaveOutcome::Persisted
        );
        // Simulate a second writer stamp.
        let mut between = saved_json(&target);
        between["settings_last_writer"] = serde_json::json!("intermediate");
        let between = serde_json::to_vec(&between).unwrap();
        fs::write(&target, &between).unwrap();
        assert_eq!(
            Config::read(&target).save_at(&target, MAX_SETTINGS).unwrap(),
            SaveOutcome::Persisted
        );
        let history = dir.join(COPIES_FOLDER);
        assert_eq!(fs::read(history.join(version_snapshot("legacy"))).unwrap(), legacy);
        assert_eq!(fs::read(history.join(version_snapshot("intermediate"))).unwrap(), between);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cli_secret_values_cover_app_and_server_secrets() {
        let config = Config {
            web_password: "web".into(),
            discord_token: "discord".into(),
            eos_client_secret: "eos".into(),
            curseforge_key: "curse".into(),
            api_keys: vec![
                ApiKey {
                    key: "key".into(),
                    ..Default::default()
                },
                ApiKey::default(),
            ],
            hooks: vec![NamedHook {
                url: "hook".into(),
                ..Default::default()
            }],
            servers: vec![Server {
                rcon_password: "admin".into(),
                server_password: "join".into(),
                webhook_url: "server-hook".into(),
                tool_access: 2,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            config.secret_values(),
            ["web", "discord", "eos", "curse", "key", "hook", "admin", "join", "server-hook"]
        );
        assert!(Config::default().secret_values().is_empty());
        assert_eq!(config.servers[0].with_settings_of(Server::default()).tool_access, 2);
    }

    /// The sealing normaliser itself, so a golden can't pass by hiding something.
    #[test]
    fn golden_normaliser_only_hides_long_hex_strings() {
        assert_eq!(
            golden_unsealed(
                r#"{"a": "0123456789abcdef0123456789abcdef", "b": "plain", "c": "say \"hi\" 0123456789abcdef0123456789abcdef", "d": 12}"#
            ),
            r#"{"a": "<sealed>", "b": "plain", "c": "say \"hi\" 0123456789abcdef0123456789abcdef", "d": 12}"#
        );
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn one_unreadable_secret_or_edit_still_loads_every_server() {
        let (dir, target) = settings_in("cfg01");
        let install = dir.join("Second");
        let second = Server {
            folder: install.to_string_lossy().into_owned(),
            ..Server::default()
        };
        fs::create_dir_all(second.ini_dir()).unwrap();
        fs::write(
            second.ini_dir().join("GameUserSettings.ini"),
            "[ServerSettings]\r\nServerAdminPassword=ini-admin\r\nServerPassword=ini-join\r\n",
        )
        .unwrap();
        // Valid hex, but not something this Windows user's DPAPI made.
        let lost = serde_json::json!({"dpapi_v1": "00112233445566778899aabbccddeeff"});
        let raw = serde_json::to_vec(&serde_json::json!({
            "dynamic_port": 4321,
            "servers": [
                {"name": "First", "endpoint": "one", "rcon_password": "own-admin", "server_password": "own-join", "pending_ini": [["Game.ini", "A", "K", "V"]]},
                {"name": "Second", "endpoint": "two", "folder": second.folder, "rcon_password": lost, "server_password": 123,
                    "pending_files": [["Game.ini", lost]],
                    "pending_ini": [["Game.ini", "A", "K", lost], ["Game.ini", "A", "Good", "V"], ["Launcher.ini", "A", "K", "V"], "nonsense"]},
                {"name": "Third", "endpoint": "three", "rcon_password": lost, "pending_files": "nonsense"},
            ],
        })).unwrap();
        fs::write(&target, &raw).unwrap();
        let loaded = Config::read(&target);
        assert!(loaded.recovery.is_none(), "starting with defaults is never the only way out");
        assert_eq!((loaded.servers.len(), loaded.dynamic_port, loaded.no_save), (3, 4321, false));
        assert!(loaded.lost_secrets, "the flag the window turns into a bell entry");
        let [first, second, third] = &loaded.servers[..] else { panic!() };
        assert_eq!(
            (
                first.rcon_password.as_str(),
                first.server_password.as_str(),
                first.pending_ini.len()
            ),
            ("own-admin", "own-join", 1)
        );
        assert_eq!(
            (second.rcon_password.as_str(), second.server_password.as_str()),
            ("ini-admin", "ini-join"),
            "what the game has is kept, so a start doesn't blank it"
        );
        assert!(second.pending_files.is_empty());
        assert_eq!(second.pending_ini, [["Game.ini", "A", "Good", "V"].map(String::from)]);
        assert!(third.rcon_password.is_empty() && third.pending_files.is_empty());
        let note = loaded.load_problem.clone().unwrap();
        assert!(
            note.contains("config.unreadable-") && note.contains("Second") && note.contains("Third") && !note.contains("First"),
            "{note}"
        );
        let kept = || {
            fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .find(|e| e.file_name().to_string_lossy().starts_with("config.unreadable-"))
                .map(|e| fs::read(e.path()).unwrap())
        };
        assert_eq!(kept().as_deref(), Some(&raw[..]), "kept before any save");
        assert_eq!(loaded.save_at(&target, MAX_SETTINGS).unwrap(), SaveOutcome::Persisted);
        assert_eq!(kept().as_deref(), Some(&raw[..]), "and after it");
        let again = Config::read(&target);
        assert!(
            again.load_problem.is_none() && !again.lost_secrets && again.servers.len() == 3,
            "the next start has nothing to say"
        );
        // A copy that can't be kept still loads the servers, but nothing may be saved over the original.
        fs::write(&target, &raw).unwrap();
        for entry in fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("config.unreadable-"))
        {
            fs::remove_file(entry.path()).unwrap();
        }
        KEEP_FAILS.with(|fails| fails.set(true));
        let held = Config::read(&target);
        KEEP_FAILS.with(|fails| fails.set(false));
        assert!(held.no_save && held.servers.len() == 3);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn a_lost_password_holds_that_servers_starts_until_it_is_set_or_given_up() {
        let (dir, target) = settings_in("cfg01-hold");
        let lost = serde_json::json!({"dpapi_v1": "00112233445566778899aabbccddeeff"});
        let raw = serde_json::to_vec(&serde_json::json!({"servers": [
            {"name": "Join", "endpoint": "join", "rcon_password": "own", "server_password": lost},
            {"name": "Admin", "endpoint": "admin", "rcon_password": lost},
            {"name": "Spectator", "endpoint": "spectator", "rcon_password": "own", "pending_ini": [["GameUserSettings.ini", "ServerSettings", "SpectatorPassword", lost]]},
            {"name": "Fine", "endpoint": "fine", "rcon_password": "own", "pending_files": [["Game.ini", lost]], "pending_ini": [["Game.ini", "A", "Rate", lost]]},
        ]})).unwrap();
        fs::write(&target, &raw).unwrap();
        let loaded = Config::read(&target);
        let check = |config: &Config| {
            for (server, what) in config.servers.iter().zip(["join password", "admin password", "SpectatorPassword"]) {
                assert!(
                    server.start_hold().is_some_and(|hold| hold.contains(what)),
                    "{}: {:?}",
                    server.name,
                    server.start_hold()
                );
            }
            assert_eq!(config.servers[3].start_hold(), None, "no password was lost");
        };
        check(&loaded);
        // It outlasts a save and the next start, when nothing is unreadable any more.
        assert_eq!(loaded.save_at(&target, MAX_SETTINGS).unwrap(), SaveOutcome::Persisted);
        let mut again = Config::read(&target);
        assert!(!again.lost_secrets);
        check(&again);
        // Setting the password ends it, and so does giving it up.
        again.servers[0].server_password = "new".into();
        again.servers[1].rcon_password = "new".into();
        again.servers[2].missing_secrets.clear();
        assert!(again.servers[..3].iter().all(|server| server.start_hold().is_none()));
        assert_eq!(again.save_at(&target, MAX_SETTINGS).unwrap(), SaveOutcome::Persisted);
        assert!(Config::read(&target).servers[..3]
            .iter()
            .all(|server| server.start_hold().is_none()));
        fs::remove_dir_all(dir).unwrap();
    }

    /// As while Windows can't reach the key the secrets were sealed with.
    #[cfg(windows)]
    fn unsealing_fails<T>(work: impl FnOnce() -> T) -> T {
        crate::secure::UNSEAL_FAILS.with(|fails| fails.set(true));
        let done = work();
        crate::secure::UNSEAL_FAILS.with(|fails| fails.set(false));
        done
    }

    #[cfg(windows)]
    #[test]
    fn a_secret_that_cant_be_unsealed_now_is_written_back_and_read_again_later() {
        let (dir, target) = settings_in("cfg01-transient");
        let mut server = Server {
            name: "One".into(),
            endpoint: "one".into(),
            folder: dir.join("Install").to_string_lossy().into_owned(),
            rcon_password: "fixture-admin".into(),
            server_password: "fixture-join".into(),
            webhook_url: "https://discord.example/1".into(),
            ..Server::default()
        };
        server.pending_files.push(["Game.ini".into(), "[A]\nK=1\n".into()]);
        server.pending_ini.push([
            "GameUserSettings.ini".into(),
            "ServerSettings".into(),
            "SpectatorPassword".into(),
            "fixture-watch".into(),
        ]);
        server.pending_ini.push(["Game.ini".into(), "A".into(), "Rate".into(), "2".into()]);
        fs::create_dir_all(server.ini_dir()).unwrap();
        fs::write(
            server.ini_dir().join("GameUserSettings.ini"),
            "[ServerSettings]\nServerPassword=older\nServerAdminPassword=older\nSpectatorPassword=older\n",
        )
        .unwrap();
        let good = Config {
            servers: vec![
                server,
                Server {
                    name: "Two".into(),
                    endpoint: "two".into(),
                    rcon_password: "own".into(),
                    ..Server::default()
                },
            ],
            discord_token: "fixture-discord".into(),
            web_password: "fixture-web".into(),
            curseforge_key: "fixture-curse".into(),
            eos_client_secret: "fixture-eos".into(),
            hooks: vec![NamedHook {
                name: "Ops".into(),
                url: "https://discord.example/2".into(),
                ..NamedHook::default()
            }],
            rcon_profiles: vec![RconProfile {
                name: "Remote".into(),
                host: "h".into(),
                port: 1,
                password: "fixture-remote".into(),
                ..RconProfile::default()
            }],
            api_keys: vec![ApiKey {
                description: "Bot".into(),
                key: "fixture-key".into(),
                created: 7,
                ..ApiKey::default()
            }],
            ..Config::default()
        };
        assert_eq!(good.save_at(&target, MAX_SETTINGS).unwrap(), SaveOutcome::Persisted);
        let json = || serde_json::from_slice::<serde_json::Value>(&fs::read(&target).unwrap()).unwrap();
        let sealed = json();
        let copies = || {
            fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("config.unreadable-"))
                .count()
        };
        for changed in [4321, 4322, 4323] {
            let mut blank = unsealing_fails(|| Config::read(&target));
            assert!(
                blank.discord_token.is_empty()
                    && blank.web_password.is_empty()
                    && blank.hooks[0].url.is_empty()
                    && blank.api_keys[0].key.is_empty()
            );
            let one = &blank.servers[0];
            assert_eq!(
                (one.rcon_password.as_str(), one.server_password.as_str()),
                ("older", "older"),
                "what its own game has is used meanwhile"
            );
            assert_eq!(one.start_hold(), None, "so it isn't kept down");
            assert!(blank.servers[1].start_hold().is_some(), "one with nothing to use is");
            let note = blank.load_problem.clone().unwrap();
            assert!(
                note.contains("admin password of One") && note.contains("join password of One"),
                "{note}"
            );
            if changed == 4321 {
                assert!(
                    note.contains("SpectatorPassword") && note.contains("Rate") && note.contains("Game.ini"),
                    "what was dropped is named: {note}"
                );
            }
            assert!(one.pending_ini.is_empty() && one.pending_files.is_empty());
            blank.dynamic_port = changed;
            blank.servers.swap(0, 1);
            blank.forget_replaced();
            assert_eq!(blank.save_at(&target, MAX_SETTINGS).unwrap(), SaveOutcome::Persisted);
            blank.servers.swap(0, 1);
            assert_eq!(blank.save_at(&target, MAX_SETTINGS).unwrap(), SaveOutcome::Persisted);
            let saved = json();
            for field in [
                "discord_token",
                "web_password",
                "curseforge_key",
                "eos_client_secret",
                "hooks",
                "rcon_profiles",
                "api_keys",
            ] {
                assert_eq!(saved[field], sealed[field], "{field} is written back unchanged");
            }
            for (index, field) in [
                (0, "rcon_password"),
                (0, "server_password"),
                (0, "webhook_url"),
                (1, "rcon_password"),
            ] {
                assert_eq!(
                    saved["servers"][index][field], sealed["servers"][index][field],
                    "{field} is written back unchanged"
                );
            }
            assert_eq!(copies(), 1, "the sealed values are in the first copy already");
        }
        // Read again, but different from what is in use: that stays, and it is said each time until it is settled.
        let back = Config::read(&target);
        assert_eq!(
            (back.servers[0].rcon_password.as_str(), back.servers[0].server_password.as_str()),
            ("older", "older"),
            "never switched silently"
        );
        assert!(
            back.lost_secrets
                && back
                    .load_problem
                    .as_ref()
                    .is_some_and(|note| note.contains("join password of One") && note.contains("differ")),
            "{:?}",
            back.load_problem
        );
        assert!(back.servers.iter().all(|s| s.start_hold().is_none()));
        assert_eq!(
            (
                back.discord_token.as_str(),
                back.web_password.as_str(),
                back.hooks[0].url.as_str(),
                back.api_keys[0].key.as_str(),
                back.rcon_profiles[0].password.as_str()
            ),
            (
                "fixture-discord",
                "fixture-web",
                "https://discord.example/2",
                "fixture-key",
                "fixture-remote"
            )
        );
        assert_eq!(back.servers[0].webhook_url, "https://discord.example/1");
        assert_eq!(back.servers[1].rcon_password, "own");
        back.save_at(&target, MAX_SETTINGS).unwrap().require_persisted().unwrap();
        assert_eq!(
            json()["servers"][0]["server_password"],
            sealed["servers"][0]["server_password"],
            "and the original is still kept"
        );
        // Settled by the game having the same one.
        fs::write(
            good.servers[0].ini_dir().join("GameUserSettings.ini"),
            "[ServerSettings]\nServerPassword=fixture-join\nServerAdminPassword=fixture-admin\n",
        )
        .unwrap();
        let same = Config::read(&target);
        assert!(same.load_problem.is_none() && !same.lost_secrets);
        assert_eq!(
            (same.servers[0].rcon_password.as_str(), same.servers[0].server_password.as_str()),
            ("fixture-admin", "fixture-join")
        );
        same.save_at(&target, MAX_SETTINGS).unwrap().require_persisted().unwrap();
        assert!(
            !fs::read_to_string(&target).unwrap().contains("from_ini"),
            "nothing is left to look out for"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_password_changed_while_the_games_own_stood_in_is_the_one_that_counts() {
        let (dir, target) = settings_in("cfg01-changed");
        let server = Server {
            name: "One".into(),
            endpoint: "one".into(),
            folder: dir.join("Install").to_string_lossy().into_owned(),
            rcon_password: "admin".into(),
            server_password: "join".into(),
            ..Server::default()
        };
        fs::create_dir_all(server.ini_dir()).unwrap();
        fs::write(
            server.ini_dir().join("GameUserSettings.ini"),
            "[ServerSettings]\nServerPassword=older\nServerAdminPassword=older\n",
        )
        .unwrap();
        Config {
            servers: vec![server],
            ..Config::default()
        }
        .save_at(&target, MAX_SETTINGS)
        .unwrap()
        .require_persisted()
        .unwrap();
        // With and without the pruning a save through the engine does first.
        for pruned in [false, true] {
            let mut config = unsealing_fails(|| Config::read(&target));
            config.servers[0].server_password = if pruned { String::new() } else { "new".into() };
            if pruned {
                config.forget_replaced();
            }
            config.save_at(&target, MAX_SETTINGS).unwrap().require_persisted().unwrap();
            let back = Config::read(&target);
            assert_eq!(
                back.servers[0].server_password,
                if pruned { "" } else { "new" },
                "the operator's own change"
            );
            assert_eq!(back.servers[0].rcon_password, "older", "the other still waits for its original");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_waiting_edit_that_couldnt_be_read_never_comes_back_over_a_later_one() {
        let (dir, target) = settings_in("cfg01-stale");
        let entry = |value: &str| ["Game.ini", "A", "K", value].map(String::from);
        let server = Server {
            name: "One".into(),
            endpoint: "one".into(),
            rcon_password: "admin".into(),
            pending_files: vec![["GameUserSettings.ini".into(), "[ServerSettings]\nXPMultiplier=1\n".into()]],
            pending_ini: vec![entry("old")],
            ..Server::default()
        };
        let raw = {
            Config {
                servers: vec![server],
                ..Config::default()
            }
            .save_at(&target, MAX_SETTINGS)
            .unwrap()
            .require_persisted()
            .unwrap();
            fs::read(&target).unwrap()
        };
        let mut config = unsealing_fails(|| Config::read(&target));
        assert!(
            config
                .load_problem
                .as_ref()
                .is_some_and(|note| note.contains("GameUserSettings.ini") && note.contains("K in Game.ini")),
            "{:?}",
            config.load_problem
        );
        // A later edit is queued, applied by a start, or written straight to the file: each leaves nothing to come back.
        config.servers[0].pending_ini.push(entry("new"));
        config.save_at(&target, MAX_SETTINGS).unwrap().require_persisted().unwrap();
        let back = Config::read(&target);
        assert_eq!(
            (back.servers[0].pending_ini.clone(), back.servers[0].pending_files.len()),
            (vec![entry("new")], 0)
        );
        assert!(
            fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with("config.unreadable-") && fs::read(e.path()).unwrap() == raw),
            "the original is in the copy"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_an_access_password_with_nothing_in_effect_holds_a_server() {
        let (dir, target) = settings_in("cfg01-effective");
        let lost = serde_json::json!({"dpapi_v1": "00112233445566778899aabbccddeeff"});
        let install = |name: &str, ini: &str| {
            let server = Server {
                folder: dir.join(name).to_string_lossy().into_owned(),
                ..Server::default()
            };
            fs::create_dir_all(server.ini_dir()).unwrap();
            fs::write(server.ini_dir().join("GameUserSettings.ini"), ini).unwrap();
            server.folder
        };
        let row = |key: &str| serde_json::json!([["GameUserSettings.ini", "ServerSettings", key, lost]]);
        let raw = serde_json::json!({"servers": [
            {"name": "Has", "endpoint": "a", "rcon_password": "own", "folder": install("Has", "[ServerSettings]\nSpectatorPassword=older\n"), "pending_ini": row("SpectatorPassword")},
            {"name": "Set", "endpoint": "b", "rcon_password": "own", "server_password": "own", "pending_ini": row("ServerPassword")},
            {"name": "Token", "endpoint": "c", "rcon_password": "own", "pending_ini": row("SomeToken")},
            {"name": "File", "endpoint": "d", "rcon_password": "own", "pending_files": [["GameUserSettings.ini", lost], "nonsense"], "pending_ini": "nonsense"},
            {"name": "None", "endpoint": "e", "rcon_password": "own", "folder": install("None", ""), "pending_ini": row("SpectatorPassword")},
            {"name": "Open", "endpoint": "f", "rcon_password": "own", "pending_ini": row("ServerPassword")},
        ]});
        fs::write(&target, serde_json::to_vec(&raw).unwrap()).unwrap();
        let loaded = Config::read(&target);
        let held: Vec<&str> = loaded
            .servers
            .iter()
            .filter(|s| s.start_hold().is_some())
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(held, ["None", "Open"], "{:?}", loaded.load_problem);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_held_server_is_let_go_once_its_password_can_be_read() {
        let (dir, target) = settings_in("cfg01-retry");
        let named = |name: &str| Server {
            name: name.into(),
            endpoint: name.into(),
            rcon_password: format!("{name}-admin"),
            ..Server::default()
        };
        let mut differs = named("differs");
        differs.folder = dir.join("Install").to_string_lossy().into_owned();
        fs::create_dir_all(differs.ini_dir()).unwrap();
        fs::write(
            differs.ini_dir().join("GameUserSettings.ini"),
            "[ServerSettings]\nServerAdminPassword=older\n",
        )
        .unwrap();
        let mut same = named("same");
        same.folder = dir.join("Same").to_string_lossy().into_owned();
        fs::create_dir_all(same.ini_dir()).unwrap();
        fs::write(
            same.ini_dir().join("GameUserSettings.ini"),
            "[ServerSettings]\nServerAdminPassword=same-admin\n",
        )
        .unwrap();
        Config {
            servers: vec![named("held"), differs, same, named("set")],
            ..Config::default()
        }
        .save_at(&target, MAX_SETTINGS)
        .unwrap()
        .require_persisted()
        .unwrap();
        let mut config = unsealing_fails(|| Config::read(&target));
        config.no_save = true;
        config.servers[3].rcon_password = "operator".into();
        let engine = crate::engine::Engine::new(config, false);
        engine.live()[0].hold_told = [true; 2];
        unsealing_fails(|| engine.retry_sealed());
        assert!(engine.server(0).unwrap().start_hold().is_some(), "not yet");
        engine.retry_sealed();
        engine.retry_sealed();
        let servers = engine.config().servers.clone();
        assert!(servers.iter().all(|s| s.start_hold().is_none()));
        let passwords: Vec<&str> = servers.iter().map(|s| s.rcon_password.as_str()).collect();
        assert_eq!(
            passwords,
            ["held-admin", "older", "same-admin", "operator"],
            "one in use is never switched, nor one set since"
        );
        assert_eq!(engine.live()[0].hold_told, [false; 2]);
        let said = |name: &str| {
            crate::engine::lock(&engine.notices)
                .list()
                .iter()
                .filter(|n| n.server == name)
                .count()
        };
        assert_eq!((said("held"), said("differs"), said("same")), (1, 1, 0), "said once");
        fs::remove_dir_all(dir).unwrap();
    }

    /// A saved server whose install has `ini` as its settings file, and the file its settings are in.
    #[cfg(windows)]
    fn one_install(name: &str, ini: &str) -> (PathBuf, PathBuf, Server) {
        let (dir, target) = settings_in(name);
        let server = Server {
            name: "One".into(),
            endpoint: "one".into(),
            folder: dir.join("Install").to_string_lossy().into_owned(),
            rcon_password: "admin".into(),
            server_password: "join".into(),
            ..Server::default()
        };
        fs::create_dir_all(server.ini_dir()).unwrap();
        fs::write(server.ini_dir().join("GameUserSettings.ini"), ini).unwrap();
        Config {
            servers: vec![server.clone()],
            ..Config::default()
        }
        .save_at(&target, MAX_SETTINGS)
        .unwrap()
        .require_persisted()
        .unwrap();
        (dir, target, server)
    }

    #[cfg(windows)]
    #[test]
    fn an_empty_password_in_quotes_is_no_password() {
        for (name, value) in [("quoted", "\"\""), ("spaces", "\"  \""), ("blank", "   "), ("lone", "\"")] {
            let (dir, target, _) = one_install(
                &format!("cfg01-{name}"),
                &format!("[ServerSettings]\nServerAdminPassword=own\nServerPassword={value}\n"),
            );
            let config = unsealing_fails(|| Config::read(&target));
            assert!(
                config.servers[0].start_hold().is_some_and(|hold| hold.contains("join")),
                "{value:?} would leave it open"
            );
            assert_eq!(config.servers[0].rcon_password, "own");
            fs::remove_dir_all(dir).unwrap();
        }
        let (dir, target, _) = one_install(
            "cfg01-kept-quotes",
            "[ServerSettings]\nServerAdminPassword=own\nServerPassword=\"older\"\n",
        );
        let config = unsealing_fails(|| Config::read(&target));
        assert_eq!(
            (config.servers[0].server_password.as_str(), config.servers[0].start_hold()),
            ("older", None)
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_password_typed_into_the_settings_file_is_never_replaced_by_the_games() {
        let (dir, target, _) = one_install("cfg01-typed", "[ServerSettings]\nServerAdminPassword=older\nServerPassword=older\n");
        unsealing_fails(|| Config::read(&target))
            .save_at(&target, MAX_SETTINGS)
            .unwrap()
            .require_persisted()
            .unwrap();
        let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&target).unwrap()).unwrap();
        json["servers"][0]["server_password"] = "typed".into();
        fs::write(&target, serde_json::to_vec(&json).unwrap()).unwrap();
        let config = Config::read(&target);
        assert_eq!(
            (config.servers[0].server_password.as_str(), config.servers[0].rcon_password.as_str()),
            ("typed", "older")
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn setting_the_password_in_use_settles_which_one_counts() {
        let (dir, target, _) = one_install(
            "cfg01-settled",
            "[ServerSettings]\nServerAdminPassword=older\nServerPassword=older\n",
        );
        unsealing_fails(|| Config::read(&target))
            .save_at(&target, MAX_SETTINGS)
            .unwrap()
            .require_persisted()
            .unwrap();
        let mut config = Config::read(&target);
        assert!(config.load_problem.is_some());
        assert!(
            ManagedPassword::Admin.set(&mut config.servers[0], "older".into()),
            "a change to save, though the value is the same"
        );
        assert!(config.servers[0].password_set("server_password") && !config.servers[0].password_set("server_password"));
        config.save_at(&target, MAX_SETTINGS).unwrap().require_persisted().unwrap();
        let back = Config::read(&target);
        assert!(back.load_problem.is_none(), "{:?}", back.load_problem);
        assert_eq!(
            (back.servers[0].rcon_password.as_str(), back.servers[0].server_password.as_str()),
            ("older", "older")
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_server_held_while_its_settings_file_couldnt_be_read_is_let_go_by_it_later() {
        let (dir, target, server) = one_install("cfg01-later", "");
        let file = server.ini_dir().join("GameUserSettings.ini");
        fs::remove_file(&file).unwrap();
        let mut config = unsealing_fails(|| Config::read(&target));
        // Beside it one whose password was damaged, so it isn't kept.
        config.servers.push(Server {
            name: "Damaged".into(),
            endpoint: "two".into(),
            folder: dir.join("Two").to_string_lossy().into_owned(),
            rcon_password: "own".into(),
            missing_secrets: vec![JOIN_PASSWORD.into()],
            ..Server::default()
        });
        config.no_save = true;
        let two = config.servers[1].ini_dir();
        let engine = crate::engine::Engine::new(config, false);
        unsealing_fails(|| engine.retry_sealed());
        assert!(
            (0..2).all(|i| engine.server(i).unwrap().start_hold().is_some()),
            "nothing to read yet"
        );
        fs::write(&file, "[ServerSettings]\nServerAdminPassword=older\nServerPassword=older\n").unwrap();
        fs::create_dir_all(&two).unwrap();
        fs::write(two.join("GameUserSettings.ini"), "[ServerSettings]\nServerPassword=two\n").unwrap();
        unsealing_fails(|| engine.retry_sealed());
        let servers = engine.config().servers.clone();
        assert!(
            servers.iter().all(|s| s.start_hold().is_none()),
            "{:?}",
            servers.iter().map(Server::start_hold).collect::<Vec<_>>()
        );
        assert_eq!(
            (
                servers[0].rcon_password.as_str(),
                servers[0].server_password.as_str(),
                servers[1].server_password.as_str()
            ),
            ("older", "older", "two")
        );
        // The original is still the one that is saved.
        let mut saved = engine.config().clone();
        saved.no_save = false;
        let before: serde_json::Value = serde_json::from_slice(&fs::read(&target).unwrap()).unwrap();
        saved.save_at(&target, MAX_SETTINGS).unwrap().require_persisted().unwrap();
        let after: serde_json::Value = serde_json::from_slice(&fs::read(&target).unwrap()).unwrap();
        assert_eq!(after["servers"][0]["server_password"], before["servers"][0]["server_password"]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_kept_secret_stays_with_its_own_row() {
        let (dir, target) = settings_in("cfg01-rows");
        let hook = |name: &str, url: &str| NamedHook {
            name: name.into(),
            url: format!("https://discord.example/{url}"),
            ..NamedHook::default()
        };
        let key = |text: &str| ApiKey {
            description: "Bot".into(),
            key: text.into(),
            created: 7,
            ..ApiKey::default()
        };
        let console = |text: &str| RconProfile {
            name: "Remote".into(),
            password: text.into(),
            ..RconProfile::default()
        };
        let good = Config {
            hooks: vec![hook("Ops", "1"), hook("Ops", "2"), hook("Ops", "3")],
            api_keys: vec![key("a"), key("b")],
            rcon_profiles: vec![console("a"), console("b")],
            ..Config::default()
        };
        good.save_at(&target, MAX_SETTINGS).unwrap().require_persisted().unwrap();
        let mut config = unsealing_fails(|| Config::read(&target));
        config.hooks.remove(0);
        config.hooks[0].name = "Renamed".into();
        config.hooks.push(NamedHook {
            name: "Ops".into(),
            ..NamedHook::default()
        });
        config.api_keys.remove(0);
        config.rcon_profiles.swap(0, 1);
        config.rcon_profiles[0].host = "moved".into();
        config.forget_replaced();
        config.save_at(&target, MAX_SETTINGS).unwrap().require_persisted().unwrap();
        let back = Config::read(&target);
        let hooks: Vec<(&str, &str)> = back.hooks.iter().map(|h| (h.name.as_str(), h.url.as_str())).collect();
        assert_eq!(
            hooks,
            [
                ("Renamed", "https://discord.example/2"),
                ("Ops", "https://discord.example/3"),
                ("Ops", "")
            ]
        );
        assert_eq!(back.api_keys.iter().map(|k| k.key.as_str()).collect::<Vec<_>>(), ["b"]);
        assert_eq!(
            back.rcon_profiles.iter().map(|p| p.password.as_str()).collect::<Vec<_>>(),
            ["b", "a"]
        );
        // Forgotten on purpose, they are gone.
        let mut config = unsealing_fails(|| Config::read(&target));
        assert!(config.has_unreadable());
        config.forget_unreadable();
        assert!(!config.has_unreadable());
        config.save_at(&target, MAX_SETTINGS).unwrap().require_persisted().unwrap();
        let back = Config::read(&target);
        assert!(back.load_problem.is_none() && back.hooks.iter().all(|h| h.url.is_empty()) && back.api_keys[0].key.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_kept_secret_goes_once_it_is_replaced_or_given_up() {
        let (dir, target) = settings_in("cfg01-replaced");
        let server = Server {
            name: "One".into(),
            endpoint: "one".into(),
            rcon_password: "admin".into(),
            server_password: "join".into(),
            ..Server::default()
        };
        let good = Config {
            servers: vec![server],
            discord_token: "token".into(),
            web_password: "web".into(),
            ..Config::default()
        };
        let blank = || {
            assert_eq!(good.save_at(&target, MAX_SETTINGS).unwrap(), SaveOutcome::Persisted);
            unsealing_fails(|| Config::read(&target))
        };
        // Replaced: only what was replaced changes.
        let mut config = blank();
        config.servers[0].server_password = "new".into();
        config.discord_token = "other".into();
        config.forget_replaced();
        config.discord_token.clear();
        assert!(config.servers[0]
            .start_hold()
            .is_some_and(|hold| hold.contains("admin") && !hold.contains("join")));
        assert_eq!(config.save_at(&target, MAX_SETTINGS).unwrap(), SaveOutcome::Persisted);
        let back = Config::read(&target);
        assert_eq!(
            (back.servers[0].rcon_password.as_str(), back.servers[0].server_password.as_str()),
            ("admin", "new")
        );
        assert_eq!(
            (back.discord_token.as_str(), back.web_password.as_str()),
            ("", "web"),
            "a token set and then emptied stays empty"
        );
        // Given up: it's gone for good, and so is the hold.
        let mut config = blank();
        config.servers[0].give_up_missing();
        assert!(config.servers[0].start_hold().is_none());
        assert_eq!(config.save_at(&target, MAX_SETTINGS).unwrap(), SaveOutcome::Persisted);
        let back = Config::read(&target);
        assert!(
            back.servers[0].rcon_password.is_empty()
                && back.servers[0].server_password.is_empty()
                && back.servers[0].start_hold().is_none()
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_copied_server_keeps_the_hold_and_setting_the_lost_key_ends_it() {
        let (dir, target) = settings_in("cfg01-copy");
        let server = Server {
            name: "One".into(),
            endpoint: "one".into(),
            rcon_password: "admin".into(),
            server_password: "join".into(),
            pending_ini: vec![["GameUserSettings.ini", "ServerSettings", "SpectatorPassword", "watch"].map(String::from)],
            ..Server::default()
        };
        Config {
            servers: vec![server],
            ..Config::default()
        }
        .save_at(&target, MAX_SETTINGS)
        .unwrap()
        .require_persisted()
        .unwrap();
        let mut config = unsealing_fails(|| Config::read(&target));
        assert!(config.servers[0].clone().start_hold().is_some());
        assert!(config.servers[0].with_settings_of(Server::default()).start_hold().is_some());
        config.servers[0].rcon_password = "new".into();
        config.servers[0].server_password = "new".into();
        config.servers[0].queue_file("GameUserSettings.ini", "[A]\n".into(), true);
        assert!(
            config.servers[0].start_hold().is_some_and(|hold| hold.contains("Spectator")),
            "its password is still missing"
        );
        assert!(config.servers[0].forget_waiting_key("spectatorpassword"));
        assert!(config.servers[0].start_hold().is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn passwords_never_come_from_a_settings_file_reached_through_a_link() {
        let (dir, target) = settings_in("cfg01-linked");
        let install = |name: &str| Server {
            name: name.into(),
            endpoint: name.into(),
            folder: dir.join(name).to_string_lossy().into_owned(),
            ..Server::default()
        };
        let (one, two, three) = (install("one"), install("two"), install("three"));
        fs::create_dir_all(two.ini_dir()).unwrap();
        let file = two.ini_dir().join("GameUserSettings.ini");
        fs::write(&file, "[ServerSettings]\nServerPassword=others\n").unwrap();
        // One server's settings folder leads to another's, and a third's file is a hard link to it.
        fs::create_dir_all(one.ini_dir().parent().unwrap()).unwrap();
        fs::create_dir_all(three.ini_dir()).unwrap();
        fs::hard_link(&file, three.ini_dir().join("GameUserSettings.ini")).unwrap();
        assert!(crate::paths::junction(&one.ini_dir(), &two.ini_dir()));
        let lost = serde_json::json!({"dpapi_v1": "00112233"});
        let row = |s: &Server, password: serde_json::Value| serde_json::json!({"name": s.name, "endpoint": s.endpoint, "folder": s.folder, "server_password": password});
        let raw = serde_json::json!({"servers": [row(&one, lost.clone()), row(&two, "others".into()), row(&three, lost)]});
        fs::write(&target, serde_json::to_vec(&raw).unwrap()).unwrap();
        let loaded = Config::read(&target);
        for index in [0, 2] {
            assert!(
                loaded.servers[index].server_password.is_empty() && loaded.servers[index].start_hold().is_some(),
                "{}",
                loaded.servers[index].name
            );
        }
        fs::remove_dir(one.ini_dir()).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn settings_moved_between_servers_neither_lose_nor_spread_the_hold() {
        let held = Server {
            missing_secrets: vec!["join password".into()],
            rcon_password: "own".into(),
            ..Server::default()
        };
        assert!(
            !held.settings_json().unwrap().contains("missing_secrets"),
            "a backup says nothing of it"
        );
        assert!(
            held.with_settings_of(Server::default()).start_hold().is_some(),
            "restoring older settings doesn't bring the password back"
        );
        assert!(Server::default().with_settings_of(held.clone()).start_hold().is_none());
        assert!(!serde_json::to_string(&Server::default()).unwrap().contains("missing_secrets"));
    }

    #[test]
    fn a_password_is_never_filled_in_from_a_file_another_profile_shares() {
        let (dir, target) = settings_in("cfg01-shared");
        let one = Server {
            folder: dir.join("Install").to_string_lossy().into_owned(),
            ..Server::default()
        };
        fs::create_dir_all(one.ini_dir()).unwrap();
        fs::write(
            one.ini_dir().join("GameUserSettings.ini"),
            "[ServerSettings]\nServerPassword=others\n",
        )
        .unwrap();
        let raw = serde_json::json!({"servers": [
            {"name": "One", "endpoint": "one", "folder": one.folder, "server_password": {"dpapi_v1": "00112233"}},
            {"name": "Two", "endpoint": "two", "folder": one.folder, "server_password": "others"},
        ]});
        fs::write(&target, serde_json::to_vec(&raw).unwrap()).unwrap();
        let loaded = Config::read(&target);
        assert!(loaded.servers[0].server_password.is_empty() && loaded.servers[0].start_hold().is_some());
        assert!(loaded.servers[1].start_hold().is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_chosen_copy_with_an_unreadable_password_is_applied() {
        let (dir, target) = settings_in("cfg01-staged");
        fs::write(&target, "{}").unwrap();
        let raw = r#"{"dynamic_port":4321,"servers":[{"name":"One","endpoint":"one","rcon_password":{"dpapi_v1":"00112233"}}]}"#;
        fs::write(dir.join(STAGED_FILE), raw).unwrap();
        Config::take_staged(&target, at(1));
        let loaded = Config::read(&target);
        assert_eq!((loaded.servers.len(), loaded.dynamic_port, loaded.no_save), (1, 4321, false));
        assert!(fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("config.unreadable-") && fs::read(e.path()).unwrap() == raw.as_bytes()));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cleaning_a_file_with_unreadable_passwords_keeps_it() {
        let (dir, target) = settings_in("cfg01-clean");
        let raw = r#"{"servers":[{"name":"One","rcon_password":{"dpapi_v1":"00112233"}}]}"#;
        fs::write(&target, raw).unwrap();
        Config::clean_at(&target).unwrap();
        assert!(fs::read_dir(&dir).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with("config.unreadable-") && fs::read(e.path()).unwrap() == raw.as_bytes()), "set-aside files are pruned, so the secrets need a copy that isn't");
        fs::write(&target, r#"{"discord_token":"00112233"}"#).unwrap();
        KEEP_FAILS.with(|fails| fails.set(true));
        let refused = Config::clean_at(&target).is_err();
        KEEP_FAILS.with(|fails| fails.set(false));
        assert!(refused && target.is_file());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_empty_whole_file_queued_by_0_1_0_loads_as_one() {
        let _ = crate::secure::take_unreadable();
        let server: Server = serde_json::from_str(r#"{"pending_files":[["Game.ini",""]]}"#).unwrap();
        assert_eq!(server.pending_files, [["Game.ini".to_string(), String::new()]]);
        assert!(!crate::secure::take_unreadable());
    }

    #[test]
    fn a_number_that_cant_be_used_goes_back_to_its_default() {
        let config: Config =
            serde_json::from_str(r#"{"ui_scale":null,"window_pos":[null,0],"window_size":"big","dynamic_port":4321}"#).unwrap();
        assert_eq!(
            (config.ui_scale, config.window_pos, config.window_size, config.dynamic_port),
            (1.0, None, None, 4321)
        );
        let config: Config = serde_json::from_str(r#"{"ui_scale":1e39,"window_pos":[1e39,0.0],"window_size":[1280.5,800.0]}"#).unwrap();
        assert_eq!(
            (config.ui_scale, config.window_pos, config.window_size),
            (1.0, None, Some([1280.5, 800.0]))
        );
        let bad = Config {
            ui_scale: f32::NAN,
            window_size: Some([f32::INFINITY, 1.0]),
            ..Config::default()
        };
        let back: Config = serde_json::from_str(&serde_json::to_string(&bad).unwrap()).unwrap();
        assert_eq!((back.ui_scale, back.window_size), (1.0, None));
    }

    #[test]
    fn forgetting_directx_never_blanks_secrets() {
        let (dir, target) = settings_in("cfg10");
        let text = r#"{"directx":true,"discord_token":"00112233445566778899aabbccddeeff"}"#;
        fs::write(&target, text).unwrap();
        Config::forget_directx_at(&target);
        assert_eq!(fs::read_to_string(&target).unwrap(), text);
        fs::write(&target, r#"{"directx":true}"#).unwrap();
        Config::forget_directx_at(&target);
        assert!(!Config::parse(&target).unwrap().directx);
        fs::remove_dir_all(dir).unwrap();
    }

    /// A saved server whose own game's passwords stand in for originals that can be read again, with `more` changed in its settings.
    #[cfg(windows)]
    fn stood_in(name: &str, more: impl FnOnce(&mut Config)) -> (PathBuf, PathBuf) {
        let (dir, target, _) = one_install(name, "[ServerSettings]\nServerAdminPassword=older\nServerPassword=older\n");
        let mut config = unsealing_fails(|| Config::read(&target));
        more(&mut config);
        config.save_at(&target, MAX_SETTINGS).unwrap().require_persisted().unwrap();
        (dir, target)
    }

    /// The stand-ins are in use, and the originals are still the ones saved.
    #[cfg(windows)]
    fn still_stood_in(target: &Path, before: &serde_json::Value) {
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(target).unwrap()).unwrap();
        for field in ["rcon_password", "server_password", "from_ini"] {
            assert_eq!(saved["servers"][0][field], before["servers"][0][field], "{field}");
        }
        let back = Config::read(target);
        assert_eq!(
            (back.servers[0].rcon_password.as_str(), back.servers[0].server_password.as_str()),
            ("older", "older"),
            "never switched silently"
        );
    }

    pub(super) fn saved_json(target: &Path) -> serde_json::Value {
        serde_json::from_slice(&fs::read(target).unwrap()).unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn forgetting_directx_leaves_a_stand_in_password_in_use() {
        let (dir, target) = stood_in("fr6-directx", |config| config.directx = true);
        let before = saved_json(&target);
        Config::forget_directx_at(&target);
        assert!(!Config::parse(&target).unwrap().directx);
        still_stood_in(&target, &before);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn moving_a_due_wipe_in_a_chosen_copy_leaves_a_stand_in_password_in_use() {
        let (dir, target) = stood_in("fr6-staged", |config| config.servers[0].next_wipe = Some("2020-01-01".into()));
        let before = saved_json(&target);
        fs::rename(&target, dir.join(STAGED_FILE)).unwrap();
        fs::write(&target, "{}").unwrap();
        assert_eq!(Config::take_staged(&target, at(1)).as_deref(), Some(EARLIER_BACK));
        assert_ne!(
            saved_json(&target)["servers"][0]["next_wipe"],
            before["servers"][0]["next_wipe"],
            "it was written again"
        );
        still_stood_in(&target, &before);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn cleaning_the_settings_leaves_a_stand_in_password_in_use() {
        let (dir, target) = stood_in("fr6-clean", |_| {});
        let before = saved_json(&target);
        Config::clean_at(&target).unwrap();
        still_stood_in(&target, &before);
        fs::remove_dir_all(dir).unwrap();
    }

    /// Whether a legacy reader loads a saved server: one password or waiting edit it can't read stops it loading any.
    #[cfg(windows)]
    fn loads_in_legacy(server: &serde_json::Value) -> bool {
        use crate::secure::StoredText;
        type Entries = Vec<(WaitingIni, String, String, StoredText)>;
        let opens = |value: StoredText| match value {
            StoredText::Legacy(_text) => true,
            StoredText::Protected(sealed) => sealed.open().is_some(),
        };
        ["rcon_password", "server_password"]
            .iter()
            .all(|field| serde_json::from_value(server[field].clone()).is_ok_and(opens))
            && serde_json::from_value::<Entries>(server["pending_ini"].clone()).is_ok_and(|rows| rows.into_iter().all(|row| opens(row.3)))
    }

    #[cfg(windows)]
    #[test]
    fn a_server_held_for_something_lost_is_loaded_by_no_older_version() {
        let (dir, target) = settings_in("fr7");
        let damaged = serde_json::json!({"dpapi_v1": "00112233445566778899aabbccddeeff"});
        let raw = serde_json::json!({"servers": [
            {"name": "Password", "endpoint": "a", "rcon_password": "x", "server_password": damaged},
            {"name": "Edit", "endpoint": "b", "rcon_password": "x", "pending_ini": [["GameUserSettings.ini", "ServerSettings", "ServerPassword", damaged], ["Game.ini", "A", "K", "V"]]},
            {"name": "Other", "endpoint": "c", "rcon_password": "x", "pending_ini": [["GameUserSettings.ini", "ServerSettings", "SpectatorPassword", damaged]]},
            {"name": "Fine", "endpoint": "d", "rcon_password": "x", "pending_ini": [["Game.ini", "A", "K", damaged]]},
        ]});
        fs::write(&target, serde_json::to_vec(&raw).unwrap()).unwrap();
        let mut config = Config::read(&target);
        for _ in 0..2 {
            config.save_at(&target, MAX_SETTINGS).unwrap().require_persisted().unwrap();
            let saved = saved_json(&target);
            let loaded: Vec<bool> = saved["servers"].as_array().unwrap().iter().map(loads_in_legacy).collect();
            assert_eq!(loaded, [false, false, false, true], "each would be started open");
            config = Config::read(&target);
            assert!(
                config.load_problem.is_none() && !config.lost_secrets && config.servers.len() == 4,
                "here there is nothing new to say: {:?}",
                config.load_problem
            );
            assert!(config.servers[..3].iter().all(|s| s.start_hold().is_some()) && config.servers[3].start_hold().is_none());
            assert_eq!(config.servers[1].pending_ini, [["Game.ini", "A", "K", "V"].map(String::from)]);
        }
        // Its copies don't either.
        assert!(!loads_in_legacy(&saved_json(&target.with_extension("bak"))["servers"][0]));
        // Set again or given up, any version may start it.
        ManagedPassword::Join.set(&mut config.servers[0], "new".into());
        config.servers[1].give_up_missing();
        config.servers[2].give_up_missing();
        config.save_at(&target, MAX_SETTINGS).unwrap().require_persisted().unwrap();
        assert!(saved_json(&target)["servers"].as_array().unwrap().iter().all(loads_in_legacy));
        assert!(
            !fs::read_to_string(&target).unwrap().contains("\"held\""),
            "good settings are saved as they always were"
        );
        assert_eq!(Config::read(&target).servers[1].pending_ini.len(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_the_newest_folders_swept_are_remembered() {
        let mut swept = VecDeque::new();
        for number in 0..1000 {
            assert!(not_swept(&mut swept, Path::new(&number.to_string())));
        }
        assert_eq!(swept.len(), 256);
        assert!(!not_swept(&mut swept, Path::new("999")) && !not_swept(&mut swept, Path::new("800")));
        assert!(not_swept(&mut swept, Path::new("1")), "one long forgotten is swept again");
    }

    #[test]
    fn staging_files_a_crash_left_are_swept_on_the_first_write_to_a_folder() {
        let (dir, target) = settings_in("cfg11");
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 3600);
        let left = |name: &str, aged: bool| {
            let path = dir.join(name);
            fs::write(&path, "secret").unwrap();
            if aged {
                fs::File::options().write(true).open(&path).unwrap().set_modified(old).unwrap();
            }
            path
        };
        // No process has this id: Windows' ids stay far below it.
        let gone = [
            left(".arkhub-write-4294967288-7.tmp", true),
            left("config.json.4294967288-4.tmp", true),
        ];
        let stay = [
            left(".arkhub-write-4294967288-8.tmp", false),
            left(&format!(".arkhub-write-{}-9999999.tmp", std::process::id()), true),
            left("notes.tmp", true),
            left(".arkhub-write-12-x.tmp", true),
            left("config.json.12-4.keep", true),
            left("other.ini.4294967288-3.tmp", true),
        ];
        atomic_write(&target, b"new").unwrap();
        assert!(gone.iter().all(|path| !path.exists()), "{gone:?}");
        assert!(stay.iter().all(|path| path.exists()), "{stay:?}");
        let later = left(".arkhub-write-4294967288-9.tmp", true);
        atomic_write(&target, b"newer").unwrap();
        assert!(later.exists(), "a folder is only listed once a run");
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_file_this_run_saved_is_not_parsed_again_to_make_the_spare() {
        let (dir, target) = settings_in("cfg12");
        let mut config = Config {
            servers: vec![Server {
                rcon_password: "fixture".into(),
                ..Server::default()
            }],
            ..Config::default()
        };
        let foreign = r#"{"servers":[{"rcon_password":"plain-fixture"}]}"#;
        fs::write(&target, foreign).unwrap();
        let parsed = || SNAPSHOTS_PARSED.with(std::cell::Cell::get);
        assert_eq!(config.save_at(&target, MAX_SETTINGS).unwrap(), SaveOutcome::Persisted);
        assert!(
            !fs::read_to_string(target.with_extension("bak")).unwrap().contains("plain-fixture"),
            "a file from elsewhere is still protected"
        );
        let before = parsed();
        config.dynamic_port = 4321;
        assert_eq!(config.save_at(&target, MAX_SETTINGS).unwrap(), SaveOutcome::Persisted);
        assert_eq!(parsed(), before, "its own file needs no second look");
        fs::write(&target, foreign).unwrap();
        assert_eq!(config.save_at(&target, MAX_SETTINGS).unwrap(), SaveOutcome::Persisted);
        assert!(
            !fs::read_to_string(target.with_extension("bak")).unwrap().contains("plain-fixture"),
            "nor is one changed meanwhile trusted"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_save_waits_out_a_program_briefly_holding_the_file() {
        use std::os::windows::fs::OpenOptionsExt;
        let (dir, target) = settings_in("cfg17");
        fs::write(&target, "old").unwrap();
        // Read sharing only, as a backup program may open it: nobody may delete or replace it meanwhile.
        let held = fs::File::options().read(true).share_mode(1).open(&target).unwrap();
        let letting_go = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(250));
            drop(held);
        });
        let written = atomic_write(&target, b"new");
        letting_go.join().unwrap();
        written.unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        // One that stays held is still an error, and the old file stays.
        let held = fs::File::options().read(true).share_mode(1).open(&target).unwrap();
        assert!(atomic_write(&target, b"newer").is_err());
        drop(held);
        assert_eq!(fs::read(&target).unwrap(), b"new");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn saved_alerts_and_countdown_text_survive_new_defaults() {
        let saved = r#"{
            "shutdown_reason": "",
            "stop_texts": {"start": "Island closes in", "end": ""},
            "servers": [{"alerts": [{"message": "Bringing Island up", "enabled": false}, {"message": ""}]}]
        }"#;
        let mut config: Config = serde_json::from_str(saved).unwrap();
        config.servers[0].after_load();
        assert!(config.shutdown_reason.is_empty());
        assert_eq!(config.stop_texts.start, "Island closes in");
        assert!(config.stop_texts.end.is_empty());
        assert_eq!(config.stop_texts.minutes, "minutes");
        let alerts = &config.servers[0].alerts;
        assert_eq!(alerts[0].message, "Bringing Island up");
        assert!(!alerts[0].enabled);
        assert!(alerts[1].message.is_empty());
        assert!(alerts[2..] == crate::webhooks::default_rules()[2..]);
    }

    #[test]
    fn settings_from_a_backup_get_the_load_time_fix_ups() {
        let rules = crate::webhooks::default_rules();
        let old = Server {
            alerts: rules[..rules.len() - 1].to_vec(),
            manual_times: vec!["04:00".into(), "04:00".into()],
            ..Server::default()
        };
        let restored = Server::default().with_settings_of(old);
        assert_eq!(restored.alerts.len(), rules.len());
        assert_eq!(restored.manual_times, ["04:00"]);
    }

    #[test]
    fn new_ports_skip_ones_another_program_holds() {
        PORTS_HELD.with(|held| *held.borrow_mut() = vec![(false, 7777), (true, 27020), (false, 27015)]);
        let config = Config::default();
        assert_eq!(config.free_ports(), (7778, 27021));
        assert_eq!(config.free_udp_port(&[]), 27016);
        assert_eq!(config.copy_ports(true), (7778, 27021, Some(27016)));
        let one = Config {
            servers: vec![Server {
                udp_port: Some(27015),
                ..Server::default()
            }],
            ..Config::default()
        };
        assert_eq!(
            one.new_ports_for(0, &[], &[]),
            (7778, 27021, Some(27016)),
            "Fix ports never gives back the taken port"
        );
        PORTS_HELD.with(|held| held.borrow_mut().clear());
        assert_eq!(config.free_ports(), (7777, 27020));
    }

    #[test]
    fn a_data_port_may_share_the_servers_own_console_port_number() {
        let mut imported = Server {
            udp_port: Some(27020),
            rcon_port: 27020,
            ..Server::default()
        };
        Config::default().settle_ports(&mut imported);
        assert_eq!(
            (imported.udp_port, imported.rcon_port),
            (Some(27020), 27020),
            "one is UDP, the other TCP"
        );
        let mut own = Server {
            port: 7777,
            udp_port: Some(7777),
            ..Server::default()
        };
        Config::default().settle_ports(&mut own);
        assert_eq!(own.udp_port, Some(27015), "its own game port (UDP) still clashes");
    }

    #[test]
    fn fix_ports_keeps_the_ports_that_dont_clash() {
        let server = Server {
            port: 27505,
            rcon_port: 8765,
            udp_port: Some(27030),
            ..Server::default()
        };
        let other = Server {
            port: 27506,
            rcon_port: 27020,
            ..Server::default()
        };
        let config = Config {
            dynamic_port: 8765,
            web_port: 8766,
            servers: vec![server.clone(), other],
            ..Config::default()
        };
        assert_eq!(
            config.new_ports_for(0, &[], &[]),
            (27505, 27021, Some(27030)),
            "only the console port is on the app's page"
        );
        let with = |s: Server| Config {
            servers: vec![s, config.servers[1].clone()],
            ..config.clone()
        };
        assert_eq!(
            with(Server {
                rcon_port: 27040,
                udp_port: Some(27505),
                ..server.clone()
            })
            .new_ports_for(0, &[], &[]),
            (27505, 27040, Some(27015)),
            "only the data port is on the game port"
        );
        assert_eq!(
            with(Server {
                port: 27506,
                rcon_port: 27040,
                ..server.clone()
            })
            .new_ports_for(0, &[], &[]),
            (7777, 27040, Some(27030)),
            "only the game port is another server's"
        );
        // On separate addresses servers can share ports, so there is nothing to move.
        let apart = Config {
            servers: vec![
                Server {
                    multihome_ip: "10.0.0.5".into(),
                    rcon_port: 27020,
                    ..server
                },
                Server {
                    multihome_ip: "10.0.0.6".into(),
                    port: 27505,
                    ..config.servers[1].clone()
                },
            ],
            ..config.clone()
        };
        assert_eq!(apart.new_ports_for(0, &[], &[]), (27505, 27020, Some(27030)));
        // A port another program holds is moved, whichever it is, and the rest stay.
        let held = |ports: &[(bool, u16)]| PORTS_HELD.with(|held| *held.borrow_mut() = ports.to_vec());
        let free = with(Server {
            rcon_port: 27040,
            ..config.servers[0].clone()
        });
        for (port, moved) in [
            ((false, 27505), (7777, 27040, Some(27030))),
            ((true, 27040), (27505, 27021, Some(27030))),
            ((false, 27030), (27505, 27040, Some(27015))),
        ] {
            held(&[port]);
            assert_eq!(free.new_ports_for(0, &[], &[]), moved, "{port:?}");
        }
        // What it runs on itself isn't another program's, though Windows says it is held.
        let own = [(false, 27505), (true, 27040), (false, 27030)];
        held(&own);
        assert_eq!(free.new_ports_for(0, &own, &own), (27505, 27040, Some(27030)));
        held(&[]);
    }

    #[test]
    fn read_settings_text_enforces_exact_limit_boundary() {
        let (dir, target) = settings_in("read-settings-limit");
        let payload = "{\"dynamic_port\":8765}";
        fs::write(&target, payload).unwrap();
        let len = payload.len() as u64;
        assert_eq!(read_settings_text(&target, Some(len + 1)).unwrap(), payload);
        assert_eq!(
            read_settings_text(&target, Some(len)).unwrap_err().kind(),
            io::ErrorKind::FileTooLarge
        );
        assert_eq!(read_settings_text(&target, None).unwrap(), payload);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recovery_reads_charge_all_servers_to_one_draft_budget() {
        let row = serde_json::json!({"pending_files":[["Game.ini","X=1"]]});
        let mut remaining = 6;
        let (first, lost) = reopen_waiting(&row, "one", &mut remaining);
        assert!(lost.is_empty());
        assert_eq!(first.files[0][1], "X=1");
        let (second, lost) = reopen_waiting(&row, "two", &mut remaining);
        assert!(second.files.is_empty());
        assert_eq!(lost.len(), 1);
        assert_eq!(remaining, 0);
    }

    #[test]
    fn compressed_pending_files_preserve_foreign_rows_and_enforce_capacity() {
        let (dir, target) = settings_in("compressed-foreign-and-cap");
        let foreign_linux_zip = serde_json::json!({
            "servers": [{
                "name": "Foreign",
                "endpoint": "foreign",
                "pending_files": [["Game.ini", {"linux_zip_v1": crate::secure::linux_secret_fixture("pending_files_zip")}]]
            }]
        });
        fs::write(&target, serde_json::to_vec(&foreign_linux_zip).unwrap()).unwrap();
        let loaded = Config::read(&target);
        assert!(loaded.servers[0].pending_files.is_empty());
        assert_eq!(loaded.servers[0].foreign_pending.len(), 1);
        assert!(loaded.load_problem.is_some());
        #[cfg(any(windows, target_os = "linux"))]
        {
            #[cfg(target_os = "linux")]
            crate::secure::TEST_KEY_DIR.set(Some(dir.clone()));
            loaded.save_for_test(&target).unwrap().require_persisted().unwrap();
            let saved = saved_json(&target);
            assert_eq!(
                saved["servers"][0]["pending_files"],
                foreign_linux_zip["servers"][0]["pending_files"]
            );
            #[cfg(target_os = "linux")]
            {
                let foreign_dpapi_zip = serde_json::json!({
                    "servers": [{
                        "name": "ForeignWin",
                        "endpoint": "foreign-win",
                        "pending_files": [["Game.ini", {"dpapi_zip_v1": format!("{}01", crate::secure::DPAPI_HEADER)}]]
                    }]
                });
                fs::write(&target, serde_json::to_vec(&foreign_dpapi_zip).unwrap()).unwrap();
                let win_loaded = Config::read(&target);
                assert!(win_loaded.servers[0].pending_files.is_empty());
                assert_eq!(win_loaded.servers[0].foreign_pending.len(), 1);
                win_loaded.save_for_test(&target).unwrap().require_persisted().unwrap();
                assert_eq!(
                    saved_json(&target)["servers"][0]["pending_files"],
                    foreign_dpapi_zip["servers"][0]["pending_files"]
                );
                crate::secure::TEST_KEY_DIR.set(None);
            }
        }

        // An oversized pre-serialized ini_guard is rejected before touching existing files.
        let before = fs::read(&target).unwrap();
        let mut oversized = Config::default();
        let mut server = Server::default();
        server.ini_guards.insert("Game.ini".into(), "x".repeat(4096));
        oversized.servers.push(server);
        assert!(oversized.save_at(&target, 2048).is_err());
        assert_eq!(fs::read(&target).unwrap(), before);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn compressed_waiting_files_quarantine_unreadable_and_reject_malformed_envelopes() {
        let (dir, target) = settings_in("compressed-quarantine");
        let large = "[Section]\r\nKey=RepeatedIniLineForCompression\r\n".repeat(3000);
        assert!(large.len() > crate::secure::COMPRESS_THRESHOLD);
        let config = Config {
            servers: vec![Server {
                name: "Big".into(),
                endpoint: new_id(),
                pending_files: vec![["Game.ini".into(), large.clone()]],
                ..Server::default()
            }],
            ..Config::default()
        };
        config.save_for_test(&target).unwrap().require_persisted().unwrap();
        let saved = saved_json(&target);
        let raw_entry = &saved["servers"][0]["pending_files"][0][1];
        assert!(raw_entry.get("dpapi_zip_v1").is_some());
        assert!(serde_json::from_value::<crate::secure::StoredText>(raw_entry.clone()).is_err());
        assert!(crate::secure::open_tagged_at(None, "pending_files", raw_entry).is_none());

        // When DPAPI cannot unseal, the original file is quarantined and no garbage is queued.
        let quarantined = unsealing_fails(|| Config::read_for_test(&target));
        assert!(quarantined.servers[0].pending_files.is_empty());
        assert!(quarantined.load_problem.is_some());
        assert!(fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("config.unreadable-")));

        // Malformed compressed tags are rejected cleanly.
        for bad in [
            serde_json::json!({"dpapi_zip_v1": ""}),
            serde_json::json!({"dpapi_zip_v1": format!("{}01", crate::secure::DPAPI_HEADER), "extra": 1}),
            serde_json::json!({"linux_zip_v1": "not-valid"}),
        ] {
            let doc = serde_json::json!({"servers": [{"pending_files": [["Game.ini", bad]]}]});
            fs::write(&target, serde_json::to_vec(&doc).unwrap()).unwrap();
            let loaded = Config::read_for_test(&target);
            assert!(loaded.servers[0].pending_files.is_empty());
            assert!(loaded.servers[0].foreign_pending.is_empty());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "Allocates two ~63.9 MiB INIs to verify guarded queue save, unrelated edit, reopen, and launch::apply_ini within MAX_SETTINGS"]
    fn two_near_limit_guarded_inis_survive_save_unrelated_edit_reopen_and_apply_ini() {
        const TARGET_BYTES: usize = 67_000_000; // ~63.9 MiB (below 64 MiB MAX_LOCAL_BYTES)
        let root = crate::paths::TestDir::new("beta4-q3-near-64mib");
        let target = root.join("state").join("config.json");
        let install = root.join("install");
        let endpoint = new_id();
        let mut server = Server {
            name: "NearLimit".into(),
            folder: install.to_string_lossy().into_owned(),
            endpoint: endpoint.clone(),
            rcon_enabled: true,
            rcon_port: 27020,
            rcon_password: "admin-fixture-pass".into(),
            server_password: "join-fixture-pass".into(),
            session_name: "NearLimit Server".into(),
            ..Server::default()
        };
        let ini_dir = server.ini_dir();
        fs::create_dir_all(&ini_dir).unwrap();

        let build_ini = |header: &str, entry_prefix: &str, marker: &str, value: &str| {
            use std::fmt::Write as _;
            let mut text = String::with_capacity(TARGET_BYTES + 4096);
            text.push_str(header);
            let tail = format!("\r\n[TailCheck]\r\nTailMarker={marker}-{value}\r\n");
            let mid_at = TARGET_BYTES / 2;
            let mut mid_written = false;
            let mut index = 0u32;
            while text.len() + tail.len() + 512 < TARGET_BYTES {
                if !mid_written && text.len() >= mid_at {
                    let _ = write!(text, "[MidCheck]\r\nMidMarker={marker}-mid-{value}\r\n");
                    mid_written = true;
                }
                let _ = write!(
                    text,
                    "{entry_prefix}=(SupplyCrateClassString=\"SupplyCrate_Level03_C\",MinItemSets=1,MaxItemSets=2,NumItemSetsPower=1.0,bSetsRandomWithoutReplacement=true,ItemSets=((SetName=\"Set{index:06}\",MinNumItems=1,MaxNumItems=2,NumItemsPower=1.0,SetWeight=1.0,bItemsRandomWithoutReplacement=true,ItemEntries=((EntryWeight=1.0,ItemClassStrings=(\"PrimalItemResource_Stone_C\"),ItemsWeights=(1.0),MinQuantity=10.0,MaxQuantity=20.0,MinQuality=1.0,MaxQuality=1.0,bForceBlueprint=false,ChanceToBeBlueprintOverride=0.0)))))\r\n"
                );
                index += 1;
            }
            text.push_str(&tail);
            text
        };

        let game_base = build_ini(
            "[/Script/ShooterGame.ShooterGameMode]\r\nMatingIntervalMultiplier=1.0\r\n",
            "ConfigOverrideSupplyCrateItems",
            "game",
            "base",
        );
        let game_queued = build_ini(
            "[/Script/ShooterGame.ShooterGameMode]\r\nMatingIntervalMultiplier=0.5\r\n",
            "ConfigOverrideSupplyCrateItems",
            "game",
            "queued",
        );
        let user_header = |harvest: &str| {
            format!(
                "[ServerSettings]\r\nRCONEnabled=True\r\nRCONPort=27020\r\nServerAdminPassword=admin-fixture-pass\r\nServerPassword=join-fixture-pass\r\nHarvestAmountMultiplier={harvest}\r\n\r\n[SessionSettings]\r\nSessionName=NearLimit Server\r\n\r\n[MessageOfTheDay]\r\nMessage=\r\n\r\n[CustomLargeSection]\r\n"
            )
        };
        let user_base = build_ini(&user_header("2.0"), "CustomLargeEntry", "user", "base");
        let user_queued = build_ini(&user_header("5.0"), "CustomLargeEntry", "user", "queued");

        for (label, text) in [
            ("game_base", &game_base),
            ("game_queued", &game_queued),
            ("user_base", &user_base),
            ("user_queued", &user_queued),
        ] {
            assert!(
                text.len() >= 66_900_000 && (text.len() as u64) < crate::ini::MAX_LOCAL_BYTES,
                "{label} length {} not near 63.9 MiB",
                text.len()
            );
        }

        let game_path = ini_dir.join("Game.ini");
        let user_path = ini_dir.join("GameUserSettings.ini");
        fs::write(&game_path, &game_base).unwrap();
        fs::write(&user_path, &user_base).unwrap();

        let game_guard = crate::ini_guard::capture(&server, "Game.ini", &game_queued, Some(game_base.as_bytes())).unwrap();
        let user_guard = crate::ini_guard::capture(&server, "GameUserSettings.ini", &user_queued, Some(user_base.as_bytes())).unwrap();
        assert!(game_guard.starts_with(crate::secure::ZIP_PREFIX));
        assert!(user_guard.starts_with(crate::secure::ZIP_PREFIX));
        server.queue_file("Game.ini", game_queued.clone(), true);
        server.queue_file("GameUserSettings.ini", user_queued.clone(), true);
        server.ini_guards.insert("Game.ini".into(), game_guard);
        server.ini_guards.insert("GameUserSettings.ini".into(), user_guard);

        let mut config = Config {
            servers: vec![server],
            ..Config::default()
        };
        config.save_for_test(&target).unwrap().require_persisted().unwrap();
        assert!(fs::metadata(&target).unwrap().len() < MAX_SETTINGS);

        // Unrelated edit and second save (also exercises spare + settings-history snapshot paths).
        config.dynamic_port = 8777;
        config.servers[0].motd = "Scheduled maintenance soon".into();
        config.save_for_test(&target).unwrap().require_persisted().unwrap();
        assert!(fs::metadata(&target).unwrap().len() < MAX_SETTINGS);
        assert!(fs::metadata(target.with_extension("bak")).unwrap().len() < MAX_SETTINGS);

        // Reopen and verify the queued bodies, guards, and unrelated edit survived intact.
        let reopened = Config::read_for_test(&target);
        assert!(reopened.load_problem.is_none(), "{:?}", reopened.load_problem);
        assert!(!reopened.lost_secrets && !reopened.no_save && reopened.recovery.is_none());
        assert_eq!(reopened.dynamic_port, 8777);
        assert_eq!(reopened.servers[0].motd, "Scheduled maintenance soon");
        assert_eq!(reopened.servers[0].pending_files.len(), 2);
        assert_eq!(reopened.servers[0].ini_guards.len(), 2);
        assert_eq!(reopened.servers[0].pending_files[0][1], game_queued);
        assert_eq!(reopened.servers[0].pending_files[1][1], user_queued);

        // Actually apply via launch::apply_ini and prove lengths and intact contents for both files.
        let expected_user =
            crate::launch::preview_ini(&reopened.servers[0], "GameUserSettings.ini", &user_queued, 0, reopened.dynamic_port).unwrap();
        crate::launch::apply_ini(&reopened.servers[0], 0, reopened.dynamic_port).unwrap();

        let applied_game = fs::read_to_string(&game_path).unwrap();
        let applied_user = fs::read_to_string(&user_path).unwrap();
        assert_eq!(applied_game.len(), game_queued.len());
        assert!(applied_game.len() >= 66_900_000 && (applied_game.len() as u64) <= crate::ini::MAX_LOCAL_BYTES);
        assert!(applied_game == game_queued, "Game.ini did not match its reviewed draft");

        assert_eq!(applied_user.len(), expected_user.len());
        assert!(applied_user.len() >= 66_900_000 && (applied_user.len() as u64) <= crate::ini::MAX_LOCAL_BYTES);
        assert!(
            applied_user == expected_user,
            "GameUserSettings.ini did not match the launch preview"
        );
        assert_eq!(
            crate::ini::get(&applied_user, "ServerSettings", "HarvestAmountMultiplier").as_deref(),
            Some("5.0")
        );
        assert_eq!(
            crate::ini::get(&applied_user, "MessageOfTheDay", "Message").as_deref(),
            Some("Scheduled maintenance soon")
        );
        assert!(applied_user.contains("MidMarker=user-mid-queued"));
        assert!(applied_user.contains("TailMarker=user-queued"));

        // Clean up receipts and large safety revisions written under test LOCALAPPDATA.
        crate::ini_guard::forget_receipts(&reopened.servers[0]);
        let _ = fs::remove_dir_all(data_dir().join("IniHistory").join(crate::host::sha256_hex(endpoint.as_bytes())));
    }
}
