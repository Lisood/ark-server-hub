//! Local AsaApi package management. Engine callers hold the physical install lock
//! and stopped-profile guards for the entire mutation. Discovery never adopts files.
use crate::{config, hashing, paths};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

mod archive;
mod lifecycle;
mod metadata;
mod private;
#[cfg(feature = "desktop")]
pub(crate) mod rebind;
#[cfg(test)]
mod tests;
mod transaction;

pub(crate) use archive::inspect_zip;
#[cfg(any(feature = "desktop", test))]
pub(crate) use lifecycle::export_retained;
pub(crate) use lifecycle::{lifecycle_guard, retained_store, Lifecycle};
pub(crate) use transaction::{apply, recover};
#[cfg(feature = "desktop")]
pub(crate) use transaction::{check_before_stop, check_draft_revision, current};

const STORE: &str = ".hub-plugins";
const ACTIVE: &str = "ArkApi/Plugins";
const DISABLED: &str = ".hub-plugins/disabled";
const MANIFEST: &str = ".hub-plugins/manifest.json";
const JOURNAL: &str = ".hub-plugins/intent.json";
const MAX_META: u64 = 256 << 10;
const MAX_CONFIG: u64 = 4 << 20;
const MAX_CHANGELOG: u64 = 64 << 10;
const MAX_CHANGELOG_DISPLAY: usize = 16 << 10;
const MAX_SIZE_ENTRIES: usize = 65_536;
const MAX_SIZE_DEPTH: usize = 32;
pub(crate) const MAX_UPDATES: usize = 16;
const MAX_MANIFEST: u64 = 32 << 20;
type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Debug)]
pub(crate) struct Inventory {
    pub revision: String,
    pub plugins: Vec<Plugin>,
    pub warnings: Vec<String>,
    pub history: Vec<String>,
}
#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct Plugin {
    // Draft ownership excludes usage markers, history and unrelated plugins.
    #[serde(skip)]
    pub edit_identity: String,
    pub name: String,
    pub full_name: String,
    pub description: String,
    pub version: String,
    pub min_api_version: String,
    pub dependencies: Vec<String>,
    pub enabled: bool,
    pub essential: bool,
    pub crash_marker: bool,
    pub prevent_unloading: bool,
    pub configs: Vec<String>,
    pub warnings: Vec<String>,
    /// The only problem is that the files were replaced by hand, so `review_local_files` can accept them.
    pub files_changed: bool,
    pub managed: bool,
    pub can_rollback: bool,
    pub rollback_note: String,
    pub rollback_binaries: bool,
    /// What going back to the previous package brings back. Empty when that isn't known.
    pub previous_version: String,
    pub removed: bool,
    pub staged: Vec<String>,
    pub changelog_file: Option<String>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DataSize {
    pub total_bytes: u64,
    pub owned_bytes: Option<u64>,
    pub data_bytes: Option<u64>,
    pub files: usize,
    pub truncated: bool,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Changelog {
    pub file: String,
    pub text: String,
    pub truncated: bool,
}
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Config {
    #[serde(skip)]
    pub schema: Option<crate::plugin_schema::Schema>,
    pub text: String,
    pub revision: String,
}
#[derive(Clone, Debug)]
pub(crate) struct Package {
    pub name: String,
    pub version: String,
    pub sha256: String,
    /// The rules the Hub knows for this version's config.json.
    pub schema: Option<crate::plugin_schema::Schema>,
    pub min_api_version: String,
    pub dependencies: Vec<String>,
    pub files: Vec<String>,
    pub size: u64,
    pub changelog: Option<Changelog>,
}
/// A choice binds both the exact local bytes reviewed and the proposed result.
/// The transaction reconstructs it from the three files without accepting UI text.
#[derive(Clone, Serialize)]
pub(crate) struct MergeChoice {
    pub revision: String,
    pub result: String,
}
#[derive(Clone, Serialize)]
pub(crate) struct Update {
    pub name: String,
    pub path: PathBuf,
    pub sha256: String,
    pub merges: BTreeMap<String, MergeChoice>,
}
#[derive(Clone, Serialize)]
pub(crate) enum Action {
    UpdateSelected {
        packages: Vec<Update>,
    },
    SwitchGroup {
        name: String,
        names: Vec<String>,
        enabled: bool,
    },
    Readopt {
        name: String,
        dll: String,
        metadata: String,
        symbols: Option<(String, String)>,
        other_files: BTreeMap<String, Option<String>>,
        /// What differs from the Hub's record, for the owner to read.
        changed: Vec<String>,
        deleted: Vec<String>,
    },
    SetEnabled {
        name: String,
        enabled: bool,
    },
    Install {
        path: PathBuf,
        sha256: String,
    },
    SaveConfig {
        name: String,
        file: String,
        text: String,
        revision: String,
    },
    StageConfig {
        name: String,
        file: String,
        text: String,
        revision: String,
    },
    ApplyConfig {
        name: String,
        file: String,
    },
    DiscardConfig {
        name: String,
        file: String,
    },
    Rollback {
        name: String,
    },
    RollbackBinaries {
        name: String,
        compatibility_confirmed: bool,
    },
    Remove {
        name: String,
    },
    DeleteRetained {
        name: String,
        export: PathBuf,
    },
}
// Never include config values, local paths or installation details in
// diagnostics from worker failures, even if an entire request is logged.
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Config(<private>)")
    }
}
impl std::fmt::Debug for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::SwitchGroup { .. } => "SwitchGroup",
            Self::SetEnabled { .. } => "SetEnabled",
            Self::Readopt { .. } => "Readopt",
            Self::Install { .. } => "Install",
            Self::UpdateSelected { .. } => "UpdateSelected",
            Self::SaveConfig { .. } => "SaveConfig",
            Self::StageConfig { .. } => "StageConfig",
            Self::ApplyConfig { .. } => "ApplyConfig",
            Self::DiscardConfig { .. } => "DiscardConfig",
            Self::Rollback { .. } => "Rollback",
            Self::RollbackBinaries { .. } => "RollbackBinaries",
            Self::Remove { .. } => "Remove",
            Self::DeleteRetained { .. } => "DeleteRetained",
        })
    }
}
#[derive(Clone, Serialize, Deserialize, PartialEq)]
struct Manifest {
    #[serde(default)]
    receipts: Vec<(String, String)>,
    schema: u32,
    install: paths::FileId,
    managed: BTreeMap<String, Record>,
    history: Vec<String>,
}
#[derive(Clone, Serialize, Deserialize, PartialEq)]
struct Record {
    defaults: Option<Defaults>,
    package_hash: Option<String>,
    version: String,
    enabled: bool,
    removed: bool,
    owned: BTreeMap<String, String>,
    backup: Option<Backup>,
    #[serde(default)]
    previous_package: Option<Backup>,
    staged: BTreeMap<String, String>,
}
#[derive(Clone, Serialize, Deserialize, PartialEq)]
struct Backup {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    settings_file: Option<String>,
    defaults: Option<Defaults>,
    package_hash: Option<String>,
    id: String,
    version: String,
    enabled: bool,
    owned: BTreeMap<String, String>,
    hash: String,
    after: String,
    used: bool,
}
#[derive(Clone, Serialize, Deserialize, PartialEq)]
struct Defaults {
    id: String,
    hashes: BTreeMap<String, String>,
}
fn err(error: impl std::fmt::Display) -> String {
    error.to_string()
}
fn valid(name: &str) -> bool {
    name.is_ascii() && !name.contains(['~', '/', '\\', ':']) && !name.starts_with('.') && paths::valid_transfer_component(name)
}
fn check_path(root: &Path, path: &Path) -> Result<()> {
    paths::reject_reparse_beneath(path, root).map_err(err)
}
fn ordinary_file(path: &Path) -> Result<File> {
    let meta = fs::symlink_metadata(path).map_err(err)?;
    if !meta.is_file() || paths::is_reparse(&meta) || paths::is_linked_file(path).map_err(err)? {
        return Err("Use an ordinary local file. Hard links, shortcuts and junctions cannot be verified safely.".into());
    }
    File::open(path).map_err(err)
}
fn read(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let file = ordinary_file(path)?;
    let mut out = Vec::new();
    file.take(limit + 1).read_to_end(&mut out).map_err(err)?;
    if out.len() as u64 > limit {
        let size = match limit {
            MAX_CONFIG => "4 MiB".into(),
            MAX_META => "256 KiB".into(),
            _ => format!("{limit} bytes"),
        };
        return Err(format!("This file exceeds the limit of {size}. It was left unchanged."));
    }
    Ok(out)
}
pub(crate) fn sha(bytes: &[u8]) -> String {
    crate::secure::to_hex(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref())
}
fn encode(value: &impl Serialize) -> Result<Vec<u8>> {
    serde_json::to_vec(value).map_err(err)
}
fn root_id(root: &Path) -> Result<paths::FileId> {
    paths::FileId::directory(root).map_err(err)
}
fn space(root: &Path) -> Result<u64> {
    crate::process::disk_free(root)
        .ok_or("Unable to check free space at the plugin store.")?
        .checked_sub(64 << 20)
        .ok_or_else(|| "Leave at least 64 MiB free for the plugin recovery journal.".into())
}
fn base(enabled: bool) -> &'static str {
    if enabled {
        ACTIVE
    } else {
        DISABLED
    }
}
pub(crate) fn folder(root: &Path, name: &str, enabled: bool) -> PathBuf {
    root.join(base(enabled)).join(name)
}
fn manifest(root: &Path) -> Result<Manifest> {
    let install = root_id(root)?;
    let path = root.join(MANIFEST);
    check_path(root, &path)?;
    if root.join(STORE).try_exists().map_err(err)? {
        private::verify(&root.join(STORE)).map_err(err)?;
    }
    if !path.try_exists().map_err(err)? {
        if root.join(STORE).join("managed").try_exists().map_err(err)? {
            return Err("The Hub's record of your plugins is missing. Don't delete any plugin folders. Put Win64/.hub-plugins/manifest.json back from a backup of this server, then try again.".into());
        }
        return Ok(Manifest {
            receipts: Vec::new(),
            schema: 1,
            install,
            managed: BTreeMap::new(),
            history: Vec::new(),
        });
    }
    let data: Manifest = serde_json::from_slice(&read(&path, MAX_MANIFEST)?).map_err(|_| {
        "The Hub can't read its record of your plugins. Don't delete anything in Win64/.hub-plugins. Put manifest.json back there from a backup of this server, then try again."
    })?;
    if data.schema != 1 || data.install != install || data.managed.keys().any(|name| !valid(name)) {
        return Err("The record of plugins in this folder belongs to another server folder or Hub version. Open the original server folder, with the Hub version that last managed it.".into());
    }
    Ok(data)
}
fn publish(root: &Path, m: &Manifest) -> Result<()> {
    let bytes = encode(m)?;
    if bytes.len() as u64 > MAX_MANIFEST {
        return Err("Plugin manifest exceeds 32 MiB. Discard settings you saved for later and no longer need.".into());
    }
    config::atomic_write_private(&root.join(MANIFEST), &bytes).map_err(err)
}

#[derive(Debug)]
pub(crate) struct InstallLock(File);

impl Drop for InstallLock {
    fn drop(&mut self) {
        // A fork can briefly retain another reference to this open file.
        // Release the advisory claim as soon as the Hub finishes its work.
        let _ = self.0.unlock();
    }
}

pub(crate) fn lock(root: &Path) -> Result<InstallLock> {
    reserve(root, false)
}

pub(crate) fn start_lock(root: &Path) -> Result<InstallLock> {
    reserve(root, true)
}

fn reserve(root: &Path, launching: bool) -> Result<InstallLock> {
    #[cfg(windows)]
    {
        let resolved = fs::canonicalize(root).map_err(err)?;
        let text = resolved.to_string_lossy();
        let disk = text.strip_prefix(r"\\?\").unwrap_or(&text);
        if (disk.as_bytes().get(1) != Some(&b':') || crate::process::on_network_drive(disk))
            && (!launching || root.join(STORE).try_exists().map_err(err)?)
        {
            return Err("Plugin management requires a local Windows installation.".into());
        }
    }
    root_id(root)?;
    let path = root.join(".hub-plugins.lock");
    check_path(root, &path)?;
    let mut options = File::options();
    options.create(true).read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Create a unique claim on this directory entry. A second Hub cannot
        // open, rename or delete it, and Windows removes it on process exit.
        // CREATE_NEW prevents deleting a pre-existing file or a link on close.
        const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const DELETE_ON_CLOSE: u32 = 0x0400_0000;
        options
            .create_new(true)
            .share_mode(0)
            .custom_flags(OPEN_REPARSE_POINT | DELETE_ON_CLOSE);
    }
    // Start-all can reach two profiles sharing Win64 in parallel. Only launches
    // wait for the other writer. A manual change must fail promptly.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    // Windows denies access to the name while it removes the last claim. Longer than this is a real refusal.
    let removed = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let file = loop {
        match options.open(&path) {
            Err(e) if launching && std::time::Instant::now() < deadline
                && (matches!(e.kind(), io::ErrorKind::AlreadyExists | io::ErrorKind::WouldBlock)
                        || e.raw_os_error() == Some(32)
                        || cfg!(windows) && e.kind() == io::ErrorKind::PermissionDenied && std::time::Instant::now() < removed) => {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            result => break result,
        }
    }.map_err(|e| match e.kind(){
        io::ErrorKind::AlreadyExists|io::ErrorKind::WouldBlock=>"Another Hub operation may be using this installation. Wait for it to finish and retry. If the problem persists after all Hub processes close, inspect Win64/.hub-plugins.lock.".to_owned(),
        io::ErrorKind::PermissionDenied=>"The Hub cannot reserve this installation. Close other Hub operations and check write access to Win64.".to_owned(),
        _=>format!("Cannot reserve this installation. Check the server folder and available disk space. {e}"),
    })?;
    #[cfg(not(windows))]
    if paths::is_reparse(&file.metadata().map_err(err)?) || paths::is_linked_file(&path).map_err(err)? {
        return Err("Unsafe installation lock file.".into());
    }
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(InstallLock(file)),
            Err(std::fs::TryLockError::WouldBlock) if launching && std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(e) => return Err(format!("Cannot reserve this installation. Check for another Hub operation. {e}")),
        }
    }
}
pub(crate) fn managed_names(root: &Path) -> Result<Vec<String>> {
    let manifest = manifest(root)?;
    let disabled = root.join(DISABLED);
    check_path(root, &disabled)?;
    if disabled.try_exists().map_err(err)? {
        for entry in fs::read_dir(disabled).map_err(err)? {
            let name = entry
                .map_err(err)?
                .file_name()
                .into_string()
                .map_err(|_| "Unsupported disabled plugin name.")?;
            if manifest.managed.get(&name).is_none_or(|r| r.enabled || r.removed) {
                return Err("The Hub's record doesn't match a plugin that is turned off. Don't delete it. Open Server plugins and fix that plugin before you update ArkAPI.".into());
            }
        }
    }
    Ok(manifest.managed.into_keys().collect())
}
// The loader also walks unmanaged folders. An alias there could expose the
// disabled store despite all managed folders being in their expected places.
fn reject_loader_aliases(root: &Path, manifest: &Manifest) -> Result<()> {
    if manifest.managed.is_empty() {
        return Ok(());
    }
    let active = root.join(ACTIVE);
    check_path(root, &active)?;
    let entries = match fs::read_dir(active) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("Cannot inspect ArkApi/Plugins before launch. Check its permissions. {e}")),
    };
    for entry in entries {
        let entry = entry.map_err(err)?;
        let meta = entry.metadata().map_err(err)?;
        if paths::is_reparse(&meta) {
            return Err("ArkApi/Plugins contains a link or junction. Remove the link and verify the original plugin folders before starting ArkAPI.".into());
        }
        let name = entry.file_name();
        if !meta.is_dir() || name.to_str().is_some_and(|n| manifest.managed.contains_key(n)) {
            continue;
        }
        // Probe only the two loader candidates, never walk player data.
        for suffix in [".dll", ".dll.ArkApi"] {
            let mut leaf = name.clone();
            leaf.push(suffix);
            let path = entry.path().join(leaf);
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("Cannot inspect a plugin DLL. Check permissions under ArkApi/Plugins. {e}")),
            };
            if paths::is_reparse(&meta) || !meta.is_file() || paths::is_linked_file(&path).map_err(err)? {
                return Err("A DLL in ArkApi/Plugins is a link or an invalid file. Remove the alias and verify which plugins should load before starting ArkAPI.".into());
            }
        }
    }
    Ok(())
}
/// Return only bounded launch metadata from the manifest already validated for this start.
pub(crate) fn check_start(root: &Path) -> Result<BTreeMap<String, (bool, String)>> {
    let manifest = checked_manifest(root)?;
    Ok(manifest
        .managed
        .into_iter()
        .filter(|(name, r)| !r.removed && name.len() <= 96 && !name.chars().any(char::is_control))
        .take(256)
        .map(|(name, r)| {
            let version = if r.version.len() <= 32 && r.version.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
                r.version
            } else {
                String::new()
            };
            (name, (r.enabled, version))
        })
        .collect())
}
/// Whether a file that ArkAPI runs or reads differs from the one the Hub put there or accepted.
fn program_changed(dir: &Path, owned: &BTreeMap<String, String>) -> Result<bool> {
    for (leaf, expected) in owned {
        if !leaf.to_ascii_lowercase().ends_with(".dll") && !leaf.eq_ignore_ascii_case("PluginInfo.json") {
            continue;
        }
        if !valid(leaf) {
            return Err("Unsafe plugin manifest path.".into());
        }
        if hashing::sha256_of(&mut ordinary_file(&dir.join(leaf))?).map_err(err)?.0 != *expected {
            return Ok(true);
        }
    }
    Ok(false)
}
fn checked_manifest(root: &Path) -> Result<Manifest> {
    let m = manifest(root)?;
    reject_loader_aliases(root, &m)?;
    for (name, record) in &m.managed {
        for enabled in [true, false] {
            let dir = folder(root, name, enabled);
            check_path(root, &dir)?;
            if dir.try_exists().map_err(err)? != (!record.removed && record.enabled == enabled) {
                return Err(format!(
                    "The folder of {name} is missing or in the wrong place, or there are two copies. Open {name} in Server plugins to see what to do, then start again."
                ));
            }
        }
        if record.enabled && !record.removed {
            if let Some(hash) = &record.package_hash {
                crate::plugin_feed::allow_digest(hash)?;
            }
            let dir = folder(root, name, true);
            if dir.join(format!("{name}.dll.ArkApi")).try_exists().map_err(err)? && !reload_copy(&dir, name).map_err(err)? {
                return Err(format!(
                    "A new plugin file, {name}.dll.ArkApi, is waiting in the folder of {name}, and ArkAPI could load it. Open {name} in Server plugins to see what to do, then start again."
                ));
            }
            let dll = format!("{name}.dll");
            if program_changed(&dir, &record.owned)? {
                return Err(format!(
                    "The files of {name} changed outside the Hub. If you replaced them yourself, open {name} in Server plugins and choose Use these files. If you didn't, put the original files back."
                ));
            }
            let has = |file: &str| record.owned.keys().any(|leaf| leaf.eq_ignore_ascii_case(file));
            if !has(&dll) || !has("PluginInfo.json") {
                return Err(format!(
                    "Missing saved DLL or metadata fingerprint for {name}. Recover the complete plugin manifest before starting ArkAPI."
                ));
            }
        }
    }
    Ok(m)
}
pub(crate) fn mark_started(root: &Path) -> Result<()> {
    let mut m = checked_manifest(root)?;
    let mut changed = false;
    for record in m.managed.values_mut().filter(|r| r.enabled && !r.removed) {
        if let Some(backup) = &mut record.backup {
            changed |= !backup.used;
            backup.used = true
        }
    }
    if changed {
        publish(root, &m)?;
    }
    Ok(())
}
fn settings(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    valid(name)
        && (lower.ends_with(".ini") || lower.ends_with(".json"))
        && !["plugininfo", "offsetcrash", "backup", "journal", ".bak", ".log", "database"]
            .iter()
            .any(|key| lower.contains(key))
}
/// Keep publisher examples out of discovery without invalidating older edits and recovery journals.
fn listed_settings(name: &str) -> bool {
    settings(name)
        && !name
            .rsplit_once('.')
            .is_some_and(|(stem, _)| stem.eq_ignore_ascii_case("commented") || stem.eq_ignore_ascii_case("config-commented"))
}

pub(super) fn changelog_rank(name: &str) -> Option<usize> {
    const NAMES: [&str; 10] = [
        "changelog.md",
        "changelog.txt",
        "changes.md",
        "changes.txt",
        "release_notes.md",
        "release_notes.txt",
        "releasenotes.md",
        "releasenotes.txt",
        "whatsnew.md",
        "whatsnew.txt",
    ];
    if name.contains(['/', '\\']) || !valid(name) {
        return None;
    }
    NAMES.iter().position(|candidate| name.eq_ignore_ascii_case(candidate))
}

pub(super) fn decode_changelog(file: &str, bytes: &[u8], oversize: bool) -> Option<Changelog> {
    let decoded = match crate::ini::decode_checked(bytes) {
        Ok(text) => text,
        Err(_) if oversize => {
            // Bounded reads can slice the end of a multi-byte UTF-8 sequence.
            let mut trimmed = bytes;
            let mut found = None;
            for _ in 0..3 {
                if trimmed.is_empty() {
                    break;
                }
                trimmed = &trimmed[..trimmed.len() - 1];
                if let Ok(text) = crate::ini::decode_checked(trimmed) {
                    found = Some(text);
                    break;
                }
            }
            found?
        }
        Err(_) => return None,
    };
    let normalized = decoded.replace("\r\n", "\n").replace('\r', "\n");
    let clean: String = normalized
        .chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .collect();
    let trimmed = clean.trim_end();
    if trimmed.is_empty() {
        return None;
    }
    let (text, truncated) = if trimmed.len() > MAX_CHANGELOG_DISPLAY {
        let mut end = MAX_CHANGELOG_DISPLAY;
        while end > 0 && !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        (trimmed[..end].trim_end().to_owned(), true)
    } else {
        (trimmed.to_owned(), oversize)
    };
    if text.is_empty() {
        return None;
    }
    Some(Changelog {
        file: file.to_owned(),
        text,
        truncated,
    })
}

/// Plugins this change touches that the Hub has never recorded. The change records them as part of its own transaction.
/// Saving settings for later is left out: recording reads the whole folder, which needs a stopped install.
pub(crate) fn untracked(inventory: &Inventory, action: &Action) -> Vec<String> {
    let touched: Vec<&String> = match action {
        Action::SetEnabled { name, .. } | Action::SaveConfig { name, .. } | Action::Remove { name } => vec![name],
        Action::SwitchGroup { names, .. } => names.iter().collect(),
        Action::UpdateSelected { packages } => packages.iter().map(|p| &p.name).collect(),
        _ => vec![],
    };
    let by_hand = |name: &&String| inventory.plugins.iter().any(|p| p.name == **name && !p.managed);
    touched.into_iter().filter(by_hand).cloned().collect()
}

/// Review exactly the transitive dependencies to enable or active dependants
/// to disable. The engine derives it again from disk under the install lock.
pub(crate) fn switch_group(inventory: &Inventory, name: &str, enabled: bool) -> Result<Vec<String>> {
    let by_name = inventory
        .plugins
        .iter()
        .map(|p| (p.name.to_ascii_lowercase(), p))
        .collect::<BTreeMap<_, _>>();
    if by_name.len() != inventory.plugins.len() {
        return Err("Two plugins here have the same name. Move one of them out of the plugins folder, then scan again.".into());
    }
    let mut required = BTreeSet::new();
    let mut pending = vec![name];
    let mut dependants: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    if !enabled {
        for p in inventory.plugins.iter().filter(|p| p.enabled) {
            for dep in &p.dependencies {
                dependants.entry(dep).or_default().push(&p.name);
            }
        }
    }
    while let Some(requested) = pending.pop() {
        let p = by_name
            .get(&requested.to_ascii_lowercase())
            .filter(|p| !p.removed && p.name == requested)
            .ok_or_else(|| format!("Install required plugin {requested} first."))?;
        if p.enabled == enabled || !required.insert(p.name.clone()) {
            continue;
        }
        if !p.managed {
            return Err(format!("Open {} and fix its problem first.", p.name));
        }
        if !p.staged.is_empty() || !p.warnings.is_empty() {
            return Err(format!("Open {} first. It needs fixing, or has settings saved for later.", p.name));
        }
        if !enabled && p.essential {
            return Err(format!("The loader requires {}.", p.name));
        }
        if enabled {
            pending.extend(p.dependencies.iter().map(String::as_str));
        } else {
            pending.extend(dependants.get(p.name.as_str()).into_iter().flatten().copied());
        }
    }
    Ok(required.into_iter().collect())
}
/// Whether the file ArkAPI would swap in at the next start is the DLL already there, as it is in many
/// publishers' ZIPs. Swapping it in changes nothing.
fn reload_copy(dir: &Path, name: &str) -> io::Result<bool> {
    let [dll, copy] = ["dll", "dll.ArkApi"].map(|end| dir.join(format!("{name}.{end}")));
    if !copy.try_exists()? || !dll.try_exists()? || fs::metadata(&dll)?.len() != fs::metadata(&copy)?.len() {
        return Ok(false);
    }
    let sum = |path: &Path| {
        ordinary_file(path)
            .map_err(io::Error::other)
            .and_then(|mut file| hashing::sha256_of(&mut file))
    };
    Ok(sum(&dll)?.0 == sum(&copy)?.0)
}
fn scan(dir: &Path, name: &str, enabled: bool) -> Result<Plugin> {
    // AsaApi 2.11 uses path.filename().stem() to construct both paths. A
    // folder like Shop.old points the loader at Shop/Shop.dll, not its own DLL.
    if name.contains('.') {
        return Err("ArkAPI can't use a plugin folder with a dot in its name. If this is a backup, move it out of Win64/ArkApi/Plugins. If not, give the folder the plugin's own name. Then scan again.".into());
    }
    let mut p = Plugin {
        name: name.into(),
        enabled,
        ..Plugin::default()
    };
    let mut keys = BTreeSet::new();
    for e in fs::read_dir(dir).map_err(err)? {
        let e = e.map_err(err)?;
        let file = e
            .file_name()
            .into_string()
            .map_err(|_| "This plugin has a file name the Hub can't read. Ask the publisher for a corrected package.")?;
        let lower = file.to_ascii_lowercase();
        if !keys.insert(lower.clone()) || !valid(&file) {
            return Err(
                "This plugin has a file name the Hub can't work with. Ask the publisher for a package with plain file names.".into(),
            );
        }
        let meta = fs::symlink_metadata(e.path()).map_err(err)?;
        if paths::is_reparse(&meta) {
            return Err(
                "This plugin's folder holds a link or junction to another place. Put the real files there instead, then scan again.".into(),
            );
        }
        if !meta.is_file() {
            continue;
        }
        if lower.ends_with(".dll.arkapi") {
            if reload_copy(dir, name).map_err(err)? {
                continue;
            }
            p.warnings.push(
                "A new plugin file ending in .dll.ArkApi is waiting in this folder, and ArkAPI could load it at the next start. Move it out of the folder, then scan again. To update the plugin, use the publisher's ZIP."
                    .into(),
            )
        } else if lower == "offsetcrash.json" {
            // Keep the marker as runtime data. Only the loader can determine
            // whether a previously missing symbol is available on this boot.
            p.crash_marker = true;
        }
        if lower.ends_with(".dll") && !file.eq_ignore_ascii_case(&format!("{name}.dll")) {
            p.warnings
                .push("This folder holds more than one DLL, and the Hub can only manage plugins that have one. If the others are backups, move them out of the folder, then scan again. If the plugin needs them, manage it by hand.".into());
        }
        if settings(&file) {
            p.configs.push(file.clone())
        }
        if let Some(rank) = changelog_rank(&file) {
            let replace = p
                .changelog_file
                .as_deref()
                .and_then(changelog_rank)
                .is_none_or(|current| rank < current);
            if replace {
                p.changelog_file = Some(file);
            }
        }
    }
    p.configs
        .sort_by_cached_key(|name| (!name.eq_ignore_ascii_case("config.json"), name.to_ascii_lowercase()));
    let mut dll = ordinary_file(&dir.join(format!("{name}.dll"))).map_err(|e| {
        format!("The Hub can't read {name}.dll. Check that the file is there and that the folder has the same name, then scan again. {e}")
    })?;
    metadata::check_pe(&mut dll)?;
    let info = read(&dir.join("PluginInfo.json"), MAX_META)
        .map_err(|e| format!("The Hub can't read PluginInfo.json. Put back the publisher's copy, then scan again. {e}"))?;
    metadata::parse(&info, &mut p)
        .map_err(|e| format!("PluginInfo.json has a mistake in it. Put back the publisher's copy, then scan again. {e}"))?;
    Ok(p)
}
/// Fingerprint the interrupted transaction for a local, stopped recovery.
/// A normal inventory must never finish, roll back or delete a transaction.
#[cfg(feature = "desktop")]
pub(crate) fn pending_recovery(root: &Path) -> Result<Option<String>> {
    let journal = root.join(JOURNAL);
    check_path(root, &journal)?;
    if !journal.try_exists().map_err(err)? {
        return Ok(None);
    }
    private::verify(&root.join(STORE)).map_err(err)?;
    read(&journal, MAX_MANIFEST * 2 + 65536)
        .map(|bytes| Some(sha(&bytes)))
        .map_err(transaction::recovery_problem)
}

/// What to say when the plugin's other place is taken too. Moving this folder there would mix the two.
fn second_copy(root: &Path, name: &str, enabled: bool) -> Result<Option<String>> {
    let taken = folder(root, name, !enabled).try_exists().map_err(err)?;
    Ok(taken.then(|| {
        format!(
            "There are two copies of {name}, and this one is in Win64/{}. Move the one you don't use somewhere else, then scan again.",
            base(enabled)
        )
    }))
}

pub(crate) fn inventory(root: &Path) -> Result<Inventory> {
    let m = manifest(root)?;
    let mut warnings = Vec::new();
    let mut plugins = Vec::new();
    let mut fingerprints = Vec::new();
    let essential = metadata::essential(root).unwrap_or_else(|e| {
        warnings.push(format!(
            "The Hub can't read which plugins this server requires. Fix EssentialPlugins in Win64/config.json, then scan again. {e}"
        ));
        BTreeSet::new()
    });
    for (base, enabled) in [(ACTIVE, true), (DISABLED, false)] {
        let path = root.join(base);
        check_path(root, &path)?;
        if !path.try_exists().map_err(err)? {
            continue;
        }
        for entry in fs::read_dir(path).map_err(err)? {
            let entry = entry.map_err(err)?;
            let meta = fs::symlink_metadata(entry.path()).map_err(err)?;
            if paths::is_reparse(&meta) {
                warnings.push(format!(
                    "{} in Win64/{base} is a link to another place. Put the real folder there instead, then scan again.",
                    entry.file_name().to_string_lossy()
                ));
                continue;
            }
            if !meta.is_dir() {
                continue;
            }
            if plugins.len() >= 1024 {
                return Err("Found over 1,024 plugins. Review the installation manually.".into());
            }
            let name = entry.file_name().into_string().map_err(|_| "Invalid plugin name.")?;
            if !valid(&name) {
                warnings.push(format!(
                    "The Hub can't use a plugin folder named {name}. Move it out of Win64/{base}, then scan again."
                ));
                continue;
            }
            let mut p = scan(&entry.path(), &name, enabled).unwrap_or_else(|reason| Plugin {
                name: name.clone(),
                enabled,
                warnings: vec![reason],
                ..Plugin::default()
            });
            p.essential = essential.contains(&name.to_ascii_lowercase());
            if let Some(r) = m.managed.get(&name) {
                p.managed = true;
                p.edit_identity = sha(&encode(&(&m.install, &name, &r.version, &r.owned, &r.package_hash, &r.staged))?);
                p.staged = r.staged.keys().cloned().collect();
                p.can_rollback = r.backup.as_ref().is_some_and(|b| !b.used);
                p.rollback_binaries = r.previous_package.is_some();
                if let Some(b) = &r.backup {
                    p.rollback_note = if b.used {
                        "The plugin may have run since the last change, so undoing it is blocked to protect current data.".into()
                    } else if let Some(file) = &b.settings_file {
                        format!("Undo puts {file} back as it was before the last edit, if nothing has changed it since.")
                    } else {
                        format!(
                            "This puts the whole folder back to version {}, if its files haven't changed since.",
                            b.version
                        )
                    };
                }
                if let Some(b) = &r.previous_package {
                    p.previous_version.clone_from(&b.version);
                }
                if r.removed {
                    p.warnings.push(format!(
                        "You removed {name} here, but its folder is back. Move the folder out of Win64/{base}, then scan again."
                    ));
                } else if r.enabled != enabled {
                    p.warnings.push(second_copy(root, &name, enabled)?.unwrap_or_else(|| {
                        format!(
                            "The folder of {name} was moved by hand. Move it back to Win64/{}, then scan again.",
                            self::base(r.enabled)
                        )
                    }));
                } else if p.warnings.is_empty() && (r.version != p.version || program_changed(&entry.path(), &r.owned).unwrap_or(true)) {
                    p.files_changed = true;
                    p.warnings.push(
                        "This plugin's files were changed outside the Hub. If you replaced them yourself, choose Use these files. If you didn't, put the original files back, then scan again.".into(),
                    );
                }
            } else if !enabled {
                // Never suggest moving it to the active folder: ArkAPI would run it unchecked.
                p.warnings.push(second_copy(root, &name, enabled)?.unwrap_or_else(|| {
                    "This plugin is off and the Hub has no record of it, so it can't be turned on. Don't delete its folder. Put Win64/.hub-plugins/manifest.json back from a backup of this server, then scan again.".into()
                }));
            }
            // Beta 4 let owners save changes to files now hidden as publisher examples.
            p.configs.retain(|file| listed_settings(file) || p.staged.contains(file));
            let start = fingerprints.len();
            for leaf in ["PluginInfo.json".to_string(), format!("{name}.dll")] {
                if let Ok(meta) = fs::symlink_metadata(entry.path().join(&leaf)) {
                    fingerprints.push(format!("{name}/{leaf}:{}:{:?}", meta.len(), meta.modified().ok()));
                }
            }
            if !p.managed {
                // Putting the very same files back can give them new timestamps. Bind drafts to their contents.
                // A broken plugin has an identity too, or every scan would look like a change.
                let program = program_hashes(&entry.path(), &name).map_err(|_| &fingerprints[start..]);
                p.edit_identity = sha(&encode(&(&m.install, &name, &p.version, program))?);
            }
            plugins.push(p)
        }
    }
    for (name, r) in &m.managed {
        if !plugins.iter().any(|p| &p.name == name) {
            let mut plugin = Plugin {
                edit_identity: sha(&encode(&(&m.install, name, r))?),
                name: name.clone(),
                version: r.version.clone(),
                managed: true,
                removed: r.removed,
                enabled: r.enabled,
                can_rollback: r.removed && r.backup.is_some(),
                ..Plugin::default()
            };
            if !r.removed {
                plugin.warnings.push(format!(
                    "This plugin's folder is missing. Put it back in Win64/{} from your own backup, then scan again.",
                    base(r.enabled)
                ))
            }
            plugins.push(plugin);
        }
    }
    plugins.sort_by_cached_key(|p| p.name.to_ascii_lowercase());
    for pair in plugins.windows(2) {
        if pair[0].name.eq_ignore_ascii_case(&pair[1].name) {
            let place = |p: &Plugin| format!("Win64/{}/{}", base(p.enabled), p.name);
            warnings.push(format!(
                "There are two copies of {}, in {} and {}. Move the one you don't use somewhere else, then scan again.",
                pair[0].name,
                place(&pair[0]),
                place(&pair[1])
            ))
        }
    }
    fingerprints.sort();
    let revision = format!(
        "{}:{}",
        chrono::Utc::now().timestamp(),
        sha(&encode(&(&m, &plugins, &warnings, fingerprints))?)
    );
    Ok(Inventory {
        revision,
        plugins,
        warnings,
        history: m.history,
    })
}
fn program_hashes(dir: &Path, name: &str) -> Result<(String, String)> {
    let dll = hashing::sha256_of(&mut ordinary_file(&dir.join(format!("{name}.dll")))?)
        .map_err(err)?
        .0;
    let metadata = sha(&read(&dir.join("PluginInfo.json"), MAX_META)?);
    Ok((dll, metadata))
}

/// Only an absent file counts as deleted. A lock or an unsafe path must never release ownership.
/// Windows also finds a file under a name in other capitals, but a change compares exact names, so that one is absent.
fn owned_fingerprint(dir: &Path, leaf: &str) -> Result<Option<String>> {
    if !leaf.split('/').all(valid) {
        return Err("Unsafe plugin manifest path.".into());
    }
    let path = dir.join(leaf);
    check_path(dir, &path)?;
    if !path.try_exists().map_err(err)? || path.canonicalize().is_ok_and(|real| !real.ends_with(leaf)) {
        return Ok(None);
    }
    Ok(Some(hashing::sha256_of(&mut ordinary_file(&path)?).map_err(err)?.0))
}

pub(crate) fn review_local_files(root: &Path, name: &str) -> Result<Action> {
    let m = manifest(root)?;
    let r = m
        .managed
        .get(name)
        .filter(|r| !r.removed && r.staged.is_empty())
        .ok_or("Fix the installation, and apply or discard settings saved for later, first.")?;
    if let Some(hash) = &r.package_hash {
        crate::plugin_feed::allow_digest(hash)?;
    }
    let dir = folder(root, name, r.enabled);
    check_path(root, &dir)?;
    let p = scan(&dir, name, r.enabled)?;
    if let Some(warning) = p.warnings.first() {
        return Err(warning.clone());
    }
    let (dll, metadata) = program_hashes(&dir, name)?;
    let mut symbols = None;
    let expected = format!("{name}.pdb");
    for entry in fs::read_dir(&dir).map_err(err)? {
        let entry = entry.map_err(err)?;
        let leaf = entry.file_name().into_string().map_err(|_| "Unsupported filename.")?;
        if leaf.eq_ignore_ascii_case(&expected) {
            let hash = hashing::sha256_of(&mut ordinary_file(&entry.path())?).map_err(err)?.0;
            symbols = Some((leaf, hash));
            break;
        }
    }
    let mut other_files = BTreeMap::new();
    let program = format!("{name}.dll");
    for leaf in r.owned.keys() {
        if !leaf.eq_ignore_ascii_case(&program) && !leaf.eq_ignore_ascii_case("PluginInfo.json") && !leaf.eq_ignore_ascii_case(&expected) {
            let hash = owned_fingerprint(&dir, leaf).map_err(|_| {
                format!("The Hub can't check {leaf} in {name}. Close any program using the file and check its permissions, then try again.")
            })?;
            other_files.insert(leaf.clone(), hash);
        }
    }
    let (mut changed, mut deleted) = (Vec::new(), Vec::new());
    for (leaf, recorded) in &r.owned {
        let now = if leaf.eq_ignore_ascii_case(&program) {
            Some(&dll)
        } else if leaf.eq_ignore_ascii_case("PluginInfo.json") {
            Some(&metadata)
        } else if leaf.eq_ignore_ascii_case(&expected) {
            symbols.as_ref().map(|(_, hash)| hash)
        } else {
            other_files.get(leaf).and_then(Option::as_ref)
        };
        match now {
            None => deleted.push(leaf.clone()),
            Some(now) if now != recorded => changed.push(leaf.clone()),
            Some(_) => {}
        }
    }
    if let Some((leaf, _)) = symbols
        .as_ref()
        .filter(|_| !r.owned.keys().any(|leaf| leaf.eq_ignore_ascii_case(&expected)))
    {
        changed.push(leaf.clone());
    }
    Ok(Action::Readopt {
        changed,
        deleted,
        name: name.into(),
        dll,
        metadata,
        symbols,
        other_files,
    })
}

fn config_path(root: &Path, name: &str, file: &str) -> Result<PathBuf> {
    root_id(root)?;
    if !valid(name) || !settings(file) {
        return Err("Only local plugin JSON and INI settings can be edited.".into());
    }
    let mut found = None;
    for enabled in [true, false] {
        let dir = folder(root, name, enabled);
        check_path(root, &dir)?;
        if dir.try_exists().map_err(err)? && found.replace(dir).is_some() {
            return Err("This plugin has two copies.".into());
        }
    }
    let path = found.ok_or("Plugin folder missing.")?.join(file);
    check_path(root, &path)?;
    if let Some(store) = path.parent().filter(|p| p.starts_with(root.join(STORE))) {
        private::verify(&root.join(STORE)).map_err(err)?;
        root_id(store)?;
    }
    Ok(path)
}
fn schema_at(dir: &Path, name: &str, file: &str) -> Result<Option<crate::plugin_schema::Schema>> {
    let mut metadata = Plugin::default();
    metadata::parse(&read(&dir.join("PluginInfo.json"), MAX_META)?, &mut metadata)?;
    Ok(crate::plugin_schema::lookup(name, &metadata.full_name, &metadata.version, file))
}

pub(crate) fn read_config(root: &Path, name: &str, file: &str) -> Result<Config> {
    let path = config_path(root, name, file)?;
    let bytes = read(&path, MAX_CONFIG)
        .map_err(|e| format!("Cannot read the selected settings file. Scan again and check the file's permissions. {e}"))?;
    let text = crate::ini::decode_checked(&bytes).map_err(err)?;
    Ok(Config {
        schema: schema_at(path.parent().unwrap(), name, file)?,
        text,
        revision: sha(&bytes),
    })
}

pub(crate) fn read_defaults(root: &Path, name: &str, file: &str) -> Result<Config> {
    if !settings(file) {
        return Err("Unsupported plugin setting.".into());
    }
    let m = manifest(root)?;
    let original = m
        .managed
        .get(name)
        .and_then(|r| r.defaults.as_ref())
        .ok_or("No shipped defaults are available for this plugin.")?;
    let expected = original.hashes.get(file).ok_or("This file was not in the previous package.")?;
    let path = transaction::stage(root, &original.id)?.join("defaults").join(file);
    check_path(root, &path)?;
    let bytes = read(&path, MAX_CONFIG)?;
    if &sha(&bytes) != expected {
        return Err("The original defaults have changed outside the Hub.".into());
    }
    Ok(Config {
        schema: None,
        text: crate::ini::decode_checked(&bytes).map_err(err)?,
        revision: expected.clone(),
    })
}

pub(crate) fn read_zip_defaults(path: &Path, sha256: &str, file: &str) -> Result<Config> {
    if !settings(file) {
        return Err("Unsupported plugin setting.".into());
    }
    crate::plugin_feed::allow_digest(sha256)?;
    let mut source = ordinary_file(path)?;
    if source.metadata().map_err(err)?.len() > 256 << 20 || hashing::sha256_of(&mut source).map_err(err)?.0 != sha256 {
        return Err("ZIP changed after review.".into());
    }
    let size = source.metadata().map_err(err)?.len();
    archive::preflight(&mut source, size)?;
    let mut zip = zip::ZipArchive::new(source).map_err(err)?;
    if zip.has_duplicate_names() || zip.len() > 4096 {
        return Err("Invalid ZIP layout.".into());
    }
    let mut prefix = None;
    for i in 0..zip.len() {
        let entry = zip.by_index(i).map_err(err)?;
        let path = entry.name().map_err(err)?.replace('\\', "/");
        if path.to_ascii_lowercase().ends_with(".dll") && prefix.replace(archive::dll_layout(&path)?.1).is_some() {
            return Err("Ambiguous package layout.".into());
        }
    }
    let requested = format!("{}{file}", prefix.ok_or("Missing plugin DLL.")?);
    let mut config = None;
    for i in 0..zip.len() {
        let entry = zip.by_index(i).map_err(err)?;
        let name = entry.name().map_err(err)?.replace('\\', "/");
        if name != requested {
            continue;
        }
        if config.is_some() || entry.is_symlink() || entry.size() > MAX_CONFIG {
            return Err("Ambiguous or oversized package setting.".into());
        }
        let size = entry.size();
        let mut bytes = Vec::new();
        entry.take(MAX_CONFIG + 1).read_to_end(&mut bytes).map_err(err)?;
        if bytes.len() as u64 != size {
            return Err("Incomplete plugin settings.".into());
        }
        let text = crate::ini::decode_checked(&bytes).map_err(err)?;
        metadata::check_config(file, &text)?;
        config = Some(Config {
            schema: None,
            text,
            revision: sha(&bytes),
        });
    }
    config.ok_or_else(|| "No new defaults for this file.".into())
}
#[derive(Serialize, Deserialize)]
struct Proposal {
    install: paths::FileId,
    name: String,
    file: String,
    version: String,
    config: Config,
}
pub(crate) fn read_staged(root: &Path, name: &str, file: &str) -> Result<Config> {
    let m = manifest(root)?;
    let r = m.managed.get(name).ok_or("Unmanaged plugin.")?;
    let sealed = r.staged.get(file).ok_or("These saved settings no longer exist.")?;
    let plain = crate::secure::unseal_at(Some(name), "plugin_settings", sealed)
        .ok_or("These settings were saved by another Windows account or PC. Open them there, or discard them.")?;
    let draft: Proposal = serde_json::from_str(&plain).map_err(|_| "The saved settings are damaged. Discard them.")?;
    if draft.name != name || draft.file != file || draft.install != m.install || draft.version != r.version {
        return Err("The settings saved for later no longer match this plugin.".into());
    }
    Ok(draft.config)
}

#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
pub(crate) fn data_size(root: &Path, name: &str, enabled: bool) -> Result<DataSize> {
    root_id(root)?;
    if !valid(name) || name.contains('.') {
        return Err("Unsupported plugin name.".into());
    }
    let m = manifest(root)?;
    let dir = folder(root, name, enabled);
    check_path(root, &dir)?;
    if !enabled {
        private::verify(&root.join(STORE)).map_err(err)?;
    }
    let meta = fs::symlink_metadata(&dir).map_err(|_| "Plugin folder missing.")?;
    if !meta.is_dir() || paths::is_reparse(&meta) {
        return Err("A link or junction prevents measuring this plugin folder safely.".into());
    }
    let owned = m.managed.get(name).filter(|r| !r.removed && r.enabled == enabled).map(|r| &r.owned);
    let mut pending = vec![(String::new(), 0usize)];
    let mut total_bytes = 0u64;
    let mut owned_bytes = 0u64;
    let mut files = 0usize;
    let mut entries = 0usize;
    let mut truncated = false;
    while let Some((prefix, depth)) = pending.pop() {
        let current = dir.join(&prefix);
        for entry in fs::read_dir(current).map_err(err)? {
            entries += 1;
            if entries > MAX_SIZE_ENTRIES {
                truncated = true;
                pending.clear();
                break;
            }
            let entry = entry.map_err(err)?;
            let meta = fs::symlink_metadata(entry.path()).map_err(err)?;
            if paths::is_reparse(&meta) {
                return Err("A link or junction prevents measuring this plugin folder safely.".into());
            }
            let leaf = entry.file_name().into_string().map_err(|_| "Unsupported filename.")?;
            let rel = format!("{prefix}{leaf}");
            if meta.is_dir() {
                if depth >= MAX_SIZE_DEPTH {
                    truncated = true;
                    continue;
                }
                pending.push((format!("{rel}/"), depth + 1));
            } else if meta.is_file() {
                let len = meta.len();
                total_bytes = total_bytes.saturating_add(len);
                files += 1;
                if owned.is_some_and(|map| map.contains_key(&rel)) {
                    owned_bytes = owned_bytes.saturating_add(len);
                }
            }
        }
    }
    Ok(DataSize {
        total_bytes,
        owned_bytes: owned.map(|_| owned_bytes),
        data_bytes: owned.map(|_| total_bytes.saturating_sub(owned_bytes)),
        files,
        truncated,
    })
}

#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
pub(crate) fn read_changelog(root: &Path, name: &str, enabled: bool) -> Result<Option<Changelog>> {
    root_id(root)?;
    if !valid(name) || name.contains('.') {
        return Err("Unsupported plugin name.".into());
    }
    let dir = folder(root, name, enabled);
    check_path(root, &dir)?;
    if !enabled {
        private::verify(&root.join(STORE)).map_err(err)?;
    }
    let meta = fs::symlink_metadata(&dir).map_err(|_| "Plugin folder missing.")?;
    if !meta.is_dir() || paths::is_reparse(&meta) {
        return Err("A link or junction prevents reading this plugin folder safely.".into());
    }
    let mut best: Option<(usize, String)> = None;
    for entry in fs::read_dir(&dir).map_err(err)? {
        let entry = entry.map_err(err)?;
        let meta = fs::symlink_metadata(entry.path()).map_err(err)?;
        if paths::is_reparse(&meta) || !meta.is_file() {
            continue;
        }
        let Ok(file) = entry.file_name().into_string() else {
            continue;
        };
        if let Some(rank) = changelog_rank(&file) {
            if best.as_ref().is_none_or(|(current, _)| rank < *current) {
                best = Some((rank, file));
            }
        }
    }
    let Some((_, file)) = best else {
        return Ok(None);
    };
    let path = dir.join(&file);
    check_path(root, &path)?;
    let reader = ordinary_file(&path)?;
    let mut buf = Vec::new();
    reader.take(MAX_CHANGELOG + 1).read_to_end(&mut buf).map_err(err)?;
    let oversize = buf.len() as u64 > MAX_CHANGELOG;
    if oversize {
        buf.truncate(MAX_CHANGELOG as usize);
    }
    Ok(decode_changelog(&file, &buf, oversize))
}
