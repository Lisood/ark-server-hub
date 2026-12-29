//! Read external settings once, keeping the selected manager and the reviewed bytes together.
use super::*;
use serde_json::Value;
use std::io::{self, Read};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    Auto,
    Ark,
    Asa,
}

#[derive(Default)]
pub(crate) struct Settings {
    pub ark: Option<Value>,
    pub profile: Option<Value>,
    pub mods: Option<Value>,
    pub recovered: bool,
}

pub(crate) fn optional_bytes(path: &Path, limit: u64) -> io::Result<Option<Vec<u8>>> {
    let file = match std::fs::File::open(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::other("file is too large to import"));
    }
    Ok(Some(bytes))
}

pub(crate) fn read_json(path: &Path, array: bool) -> Result<Option<Value>, String> {
    let Some(bytes) = optional_bytes(path, MAX_SETTINGS_FILE).map_err(|e| format!("Cannot read {}. {e}", path.display()))? else {
        return Ok(None);
    };
    let data = ini::decode_checked(&bytes)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok());
    data.filter(|v| if array { v.is_array() } else { v.is_object() })
        .map(Some)
        .ok_or_else(|| {
            format!(
                "{} is damaged or has an unsupported format. Restore a valid copy and try again.",
                path.display()
            )
        })
}

impl Settings {
    pub fn has_map(&self) -> bool {
        self.ark
            .as_ref()
            .is_some_and(|a| get(a, "ServerMap").as_str().is_some_and(|m| !m.trim().is_empty()))
            || self.profile.as_ref().is_some_and(|p| p["MapFile"].is_string())
    }
    pub fn has_world(&self) -> bool {
        // A partial export can carry just mods or events. Copying those switches
        // must not reset the destination's alternate world and cluster.
        let names_world = |line: &Value| line.as_str().and_then(crate::launch::alt_save_folder).is_some();
        self.has_map()
            || self.ark.as_ref().is_some_and(|a| {
                !get(a, "ClusterID").is_null() || !get(a, "ClusterDirOverride").is_null() || names_world(get(a, "UserCommandLine"))
            })
            || self
                .profile
                .as_ref()
                .is_some_and(|p| !p["EnableCluster"].is_null() || p["CutomMapActivated"] == true || names_world(&p["CustomCommand"]))
    }
    fn validate_world(&self) -> Result<(), String> {
        let (map, cluster, cluster_id) = if let Some(a) = &self.ark {
            (get(a, "ServerMap"), Some(get(a, "ClusterDirOverride")), Some(get(a, "ClusterID")))
        } else if let Some(p) = &self.profile {
            (
                &p["MapFile"],
                (p["EnableCluster"] == true && p["EnableClusterCustomPath"] == true).then_some(&p["ClutserPath"]),
                (p["EnableCluster"] == true).then_some(&p["ClutserId"]),
            )
        } else {
            return Ok(());
        };
        // Backups append the cluster ID to the clusters directory as one component.
        if let Some(id) = cluster_id.and_then(Value::as_str).map(str::trim).filter(|id| !id.is_empty()) {
            if !crate::config::single_folder(id) || id.ends_with('.') {
                return Err("Check the cluster ID in the manager profile. Use a single folder name.".into());
            }
        }
        if !map.is_null() {
            let name = map.as_str().unwrap_or_default().trim();
            let name = if self.profile.is_some() {
                name.trim_end_matches(".ark")
            } else {
                name
            };
            if name.trim_end_matches("_WP").is_empty()
                || name.len() > 64
                || !name.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
            {
                return Err("The manager profile has an invalid map name. Check ServerMap or MapFile.".into());
            }
        }
        if let Some(value) = cluster {
            let raw = value.as_str().unwrap_or_default().trim();
            if raw.is_empty() && self.ark.is_some() && (value.is_null() || value.is_string()) {
                return Ok(());
            }
            if raw.is_empty() || raw.chars().any(|c| c.is_control() || c == '"') {
                return Err("Check the custom cluster directory in the manager profile.".into());
            }
            let path = Path::new(raw);
            if !foreign_path(path) {
                check_host_path(path)?;
            }
        }
        Ok(())
    }
    pub fn read(folder: &Path, source: Source) -> Result<Self, String> {
        let mut out = Self::default();
        if source != Source::Asa {
            if let Some(parent) = folder.parent() {
                let path = parent.join("Settings.config");
                let main = read_json(&path, false);
                if main
                    .as_ref()
                    .is_ok_and(|v| v.as_ref().is_some_and(|v| v.as_object().is_some_and(|obj| !obj.is_empty())))
                {
                    out.ark = main?;
                } else {
                    let backup = read_json(&parent.join("Settings.config.lastgood"), false)?;
                    if let Some(last) = backup.filter(|v| v.as_object().is_some_and(|o| !o.is_empty())) {
                        out.ark = Some(last);
                        out.recovered = true;
                    } else {
                        out.ark = main?;
                    }
                }
            }
        }
        if source != Source::Ark {
            let dir = folder.join("Profile");
            out.profile = read_json(&dir.join("serverProfil.json"), false)?;
            out.mods = read_json(&dir.join("modInfos.json"), true)?;
        }
        if out.ark.is_some() && (out.profile.is_some() || out.mods.is_some()) {
            return Err("Both ArkASM and ASADedicatedManager settings were found. Open App settings, then Import, and choose the manager that last ran this server.".into());
        }
        if let Some(data) = &out.ark {
            let mods = get(data, "ServerMods");
            if !mods.is_null()
                && !mods.as_array().is_some_and(|entries| {
                    entries.len() <= MAX_IMPORTED_MODS
                        && entries
                            .iter()
                            .all(|m| crate::arkasm_db::uint(get(m, "Id")).is_some_and(|id| id > 0))
                })
            {
                return Err("Settings.config contains an invalid or oversized ServerMods list.".into());
            }
        }
        if let Some(entries) = out.mods.as_ref().and_then(Value::as_array) {
            if entries.len() > MAX_IMPORTED_MODS
                || entries.iter().any(|m| {
                    !m.is_object()
                        || crate::arkasm_db::uint(&m["ProjectId"]).is_none_or(|id| id == 0)
                        || ["IsSelected", "IsPassiveMod", "IsDevMod"]
                            .iter()
                            .any(|&k| !m[k].is_null() && !m[k].is_boolean())
                })
            {
                return Err("modInfos.json contains an invalid or oversized mod list.".into());
            }
        }
        out.validate_world()?;
        Ok(out)
    }

    pub fn unmapped(&self) -> Vec<String> {
        let mut paths = self.profile.as_ref().map(crate::asadm::unmapped_profile).unwrap_or_default();
        if let Some(settings) = &self.ark {
            let backups = flag(get(settings, "OverrideDefaultBackupsLocation")) == Some(true);
            for (key, used) in [
                ("ClusterDirOverride", true),
                ("AltSaveDirectoryName", backups),
                ("AltSavedArksFolder", backups),
            ] {
                if let Some(raw) = get(settings, key).as_str().filter(|p| used && foreign_path(Path::new(p.trim()))) {
                    paths.push(format!("{key}: {raw}"));
                }
            }
        }
        paths
    }

    pub fn apply(&self, server: &mut Server, folder: &Path) -> Result<bool, String> {
        let mut list = self.mods.is_some();
        let mut command = None;
        let mut event = None;
        if let Some(settings) = &self.ark {
            list = get(settings, "ServerMods").is_array();
            command = get(settings, "UserCommandLine").as_str();
            event = get(settings, "ActiveEvent").as_str();
            apply_manager_settings(server, settings);
            apply_backup_location(server, settings)?;
            if get(settings, "ClusterID").as_str().is_some_and(|s| !s.trim().is_empty())
                && server.cluster_dir.trim().is_empty()
                && self.unmapped().is_empty()
            {
                if let Some(all) = folder.parent().and_then(Path::parent).filter(|p| p.is_absolute()) {
                    server.cluster_dir = all.to_string_lossy().into_owned();
                }
            }
        }
        if let Some(profile) = &self.profile {
            crate::asadm::apply_install(server, profile);
            command = profile["CustomCommand"].as_str();
            event = profile["ActiveEvent"].as_str();
        }
        if let Some(mods) = &self.mods {
            crate::mods::import_list(server, &[], true);
            crate::asadm::apply_mods(server, mods);
        }
        let mut command_mods = false;
        if command.unwrap_or_default().matches('"').count() % 2 != 0 {
            return Err("The manager command line has an unmatched quote.".into());
        }
        for token in crate::launch::split_args(command.unwrap_or_default()) {
            let Some((key, value)) = token.trim_matches('"').split_once('=') else {
                continue;
            };
            let value = value.trim_matches('"');
            if key.eq_ignore_ascii_case("-activeevent") && event.is_none() {
                set_event(server, value)?;
            }
            let passive = key.eq_ignore_ascii_case("-passivemods");
            if !list && (passive || key.eq_ignore_ascii_case("-mods")) {
                if !command_mods {
                    crate::mods::import_list(server, &[], true);
                    command_mods = true;
                }
                for raw in value.split(',').filter(|_| !value.is_empty()) {
                    let id = raw
                        .strip_suffix("-dev")
                        .unwrap_or(raw)
                        .parse::<u64>()
                        .ok()
                        .filter(|i| *i > 0)
                        .ok_or("The manager command line contains an invalid mod ID.")?;
                    server.add_mod(id);
                    if server.mods.len() > MAX_IMPORTED_MODS {
                        return Err("Too many command-line mods.".into());
                    }
                    if passive && !server.passive_mods.contains(&id) {
                        server.passive_mods.push(id);
                    }
                    if raw.ends_with("-dev") && !server.dev_mods.contains(&id) {
                        server.dev_mods.push(id);
                    }
                }
            }
        }
        if let Some(value) = event {
            set_event(server, value)?;
        }
        // A download cache can include deselected and obsolete mods. Only selections transfer.
        Ok(list || command_mods)
    }
}

fn set_event(server: &mut Server, value: &str) -> Result<(), String> {
    if value.len() > 64 || !value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')) {
        return Err("Invalid active event in the source settings.".into());
    }
    value.clone_into(&mut server.active_event);
    Ok(())
}

/// Length framing keeps absent, empty and adjacent fields distinct.
pub(crate) struct Fingerprint(ring::digest::Context);
impl Fingerprint {
    pub fn new() -> Self {
        Self(ring::digest::Context::new(&ring::digest::SHA256))
    }
    pub fn add(&mut self, bytes: &[u8]) {
        self.0.update(&(bytes.len() as u64).to_le_bytes());
        self.0.update(bytes);
    }
    pub fn finish(self) -> [u8; 32] {
        self.0.finish().as_ref().try_into().unwrap()
    }
}

pub(crate) fn read_install(server: &mut Server, settings: &Settings) -> Result<[u8; 32], String> {
    read_install_checked(server, settings, None).map(|checked| checked.fingerprint)
}

pub(crate) struct CheckedInstall {
    pub fingerprint: [u8; 32],
    pub user_settings: Option<Vec<u8>>,
}

/// Game.ini travels with the copy. Hold the exact reviewed user settings in memory until
/// the caller verifies the fingerprint and strips any foreign managed admin address.
pub(crate) fn read_install_checked(server: &mut Server, settings: &Settings, copied_to: Option<&Server>) -> Result<CheckedInstall, String> {
    let mut hash = Fingerprint::new();
    let mut user_settings = None;
    hash.add(server.folder.as_bytes());
    hash.add(&serde_json::to_vec(&(&settings.ark, &settings.profile, &settings.mods, settings.recovered)).map_err(|e| e.to_string())?);
    for name in ["GameUserSettings.ini", "Game.ini"] {
        let path = server.ini_dir().join(name);
        if let Some(bytes) = optional_bytes(&path, MAX_INI).map_err(|e| format!("Cannot read {}. {e}", path.display()))? {
            hash.add(name.as_bytes());
            hash.add(&bytes);
            if name == "GameUserSettings.ini" {
                let text = settings_text(&bytes).map_err(|e| format!("{name}: {e}"))?;
                apply_ini_settings(server, &text).map_err(|e| format!("{name}: {e}"))?;
                user_settings = Some(bytes);
            } else if let Some(destination) = copied_to {
                let copied =
                    optional_bytes(&destination.ini_dir().join(name), MAX_INI).map_err(|e| format!("Cannot verify {name}. {e}"))?;
                if copied.as_ref() != Some(&bytes) {
                    return Err(format!("{name} changed during the copy. Check the source and repeat the import."));
                }
            }
        }
    }
    settings.apply(server, Path::new(&server.folder.clone()))?;
    hash.add(server.backup_dir.as_bytes());
    if crate::launch::alt_save_unusable(&server.extra_args) {
        return Err("Check AltSaveDirectoryName in the source launch options before importing.".into());
    }
    Ok(CheckedInstall {
        fingerprint: hash.finish(),
        user_settings,
    })
}

// Never open an untrusted share while previewing a manager file. A disconnected
// mapping may report DRIVE_UNKNOWN or DRIVE_NO_ROOT_DIR instead of DRIVE_REMOTE.
#[cfg(windows)]
fn remote_backup(path: &Path, drive_type: impl FnOnce(u8) -> u32) -> Result<bool, String> {
    use std::path::{Component, Prefix};
    let invalid = "Choose an ordinary drive or UNC share for ArkASM backups. Device paths are unsupported.";
    crate::paths::check_transfer_name(&path.join("Archive")).map_err(|_| invalid)?;
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return Err(invalid.into());
    };
    match prefix.kind() {
        Prefix::Disk(letter) => Ok(matches!(drive_type(letter), 0 | 1 | 4)),
        Prefix::UNC(host, share) if [host, share].iter().all(|n| n.to_str().is_some_and(crate::config::single_folder)) => Ok(true),
        _ => Err(invalid.into()),
    }
}

/// ArkASM stores the backup base separately from the world's launch options.
/// Some exports also supply the final map directory. Never append that leaf twice.
fn apply_backup_location(server: &mut Server, settings: &Value) -> Result<(), String> {
    let enabled = get(settings, "OverrideDefaultBackupsLocation");
    match flag(enabled) {
        Some(false) => return Ok(()),
        None if enabled.is_null() => return Ok(()),
        None => return Err("Check OverrideDefaultBackupsLocation in Settings.config. Choose true or false.".into()),
        Some(true) => {}
    }
    let field = |name| get(settings, name).as_str().map(str::trim).filter(|s| !s.is_empty());
    let root = field("AltSaveDirectoryName");
    let expanded = field("AltSavedArksFolder");
    let raw = root.or(expanded).ok_or(
        "ArkASM's backup override is on but the folder is missing. Set the backup folder in Settings.config or turn off the override.",
    )?;
    // Foreign paths are listed for mapping by the caller, even for a file-only copy.
    if foreign_path(Path::new(raw)) {
        return Ok(());
    }
    let path = Path::new(raw);
    if check_host_path(path).is_err()
        || raw.chars().any(|c| c.is_control() || c == '"')
        || path.components().any(|p| matches!(p, std::path::Component::ParentDir))
    {
        return Err(format!(
            "Check the ArkASM backup folder {raw}. Choose a full drive or shared folder path."
        ));
    }
    #[cfg(windows)]
    let remote = remote_backup(path, crate::process::drive_type)?;
    #[cfg(not(windows))]
    let remote = false;

    let target = server.backups_dir();
    let leaf = target.file_name().ok_or("Check the map name before importing the backup folder.")?;
    let ends_in_map = path
        .file_name()
        .is_some_and(|n| n == leaf || cfg!(windows) && n.eq_ignore_ascii_case(leaf));
    let base = if root.is_none() {
        path.parent().filter(|_| ends_in_map).ok_or_else(|| {
            format!(
                "The saved backup path {raw} does not end in {}. Check the map and backup folder.",
                leaf.to_string_lossy()
            )
        })?
    } else if ends_in_map && (expanded.is_some_and(|p| Path::new(p) == path) || !remote && !crate::backup::list(path).is_empty()) {
        let nested = path.join(leaf);
        if !remote && !crate::backup::list(&nested).is_empty() {
            return Err(format!(
                "Backups exist in both {raw} and {}. Check the ArkASM backup folder before importing.",
                nested.display()
            ));
        }
        path.parent().ok_or("Check the ArkASM backup folder.")?
    } else {
        path
    };
    server.backup_dir = base.to_string_lossy().into_owned();
    if remote {
        return Ok(());
    }
    let destination = server.backups_dir();
    for ancestor in destination.ancestors() {
        match std::fs::metadata(ancestor) {
            Ok(info) if info.is_dir() => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if cfg!(windows) && ancestor.parent().is_none() {
                    // A disconnected drive letter must remain the destination, never fall back to local saves.
                    return Ok(());
                }
                continue;
            }
            _ => break,
        }
    }
    Err(format!(
        "ArkASM backup folder {} is unavailable. Check the drive and folder before importing.",
        destination.display()
    ))
}

pub(crate) fn summary(s: &Server, show_backups: bool) -> String {
    let mut mods = s
        .mods
        .iter()
        .take(20)
        .map(|id| {
            let mut label = id.to_string();
            if s.dev_mods.contains(id) {
                label.push_str("-dev");
            }
            if s.passive_mods.contains(id) {
                label.push_str(" (passive)");
            }
            label
        })
        .collect::<Vec<_>>()
        .join(", ");
    if s.mods.len() > 20 {
        mods.push_str(&format!(" and {} more", s.mods.len() - 20));
    }
    let mut line = format!(
        "{}, Game {}, RCON {} ({}), Join password {}, {} mods",
        s.map,
        s.port,
        if s.rcon_enabled { "on" } else { "off" },
        s.rcon_port,
        if s.server_password.is_empty() { "off" } else { "set" },
        s.mods.len()
    );
    if !mods.is_empty() {
        line.push_str(&format!(" [{mods}]"));
    }
    if !s.active_event.is_empty() {
        line.push_str(&format!(", Event {}", s.active_event));
    }
    if !s.cluster_id.is_empty() {
        line.push_str(&format!(", Cluster {} ({})", s.cluster_id, s.cluster_dir));
    }
    if let Some(alt) = crate::launch::alt_save_folder(&s.extra_args) {
        line.push_str(&format!(", World {alt}"));
    }
    if s.auto_start {
        line.push_str(", Automatic start on");
    }
    if !s.webhook_url.is_empty() {
        line.push_str(", Webhook set");
    }
    if show_backups {
        line.push_str(&format!("\nBackups: {}", s.backups_dir().display()));
    }
    line
}

#[cfg(test)]
mod tests {
    #[test]
    fn partial_commands_only_replace_world_settings_when_they_select_a_world() {
        use super::Settings;
        use serde_json::json;
        for (command, selects_world) in [
            ("", false),
            ("-mods=42 -activeevent=Summer", false),
            ("?ServerPVE=True?AltSaveDirectoryName=World", true),
        ] {
            let ark = Settings {
                ark: Some(json!({"UserCommandLine":command})),
                ..Default::default()
            };
            let asa = Settings {
                profile: Some(json!({"CustomCommand":command})),
                ..Default::default()
            };
            assert_eq!(ark.has_world(), selects_world);
            assert_eq!(asa.has_world(), selects_world);
        }
        let custom = Settings {
            profile: Some(json!({"CutomMapActivated":true,"CutomMapPath":"Saved/World"})),
            ..Default::default()
        };
        assert!(custom.has_world());
    }

    #[test]
    fn manager_world_and_cluster_folders_must_remain_single_components() {
        use super::Settings;
        use serde_json::json;
        for id in ["..", "../Other", r"X:\Data", r"\\nas\folder", "bad."] {
            let ark = Settings {
                ark: Some(json!({"ClusterID": id})),
                ..Default::default()
            };
            let asa = Settings {
                profile: Some(json!({"EnableCluster":true,"ClutserId":id})),
                ..Default::default()
            };
            assert!(ark.validate_world().is_err());
            assert!(asa.validate_world().is_err());
        }
        let stale = Settings {
            profile: Some(json!({"EnableCluster":false,"ClutserId":"../Other"})),
            ..Default::default()
        };
        assert!(stale.validate_world().is_ok());
        let empty_leaf = Settings {
            ark: Some(json!({"ServerMap":"_WP"})),
            ..Default::default()
        };
        assert!(empty_leaf.validate_world().is_err());
    }

    #[test]
    fn invalid_or_ambiguous_arkasm_backup_overrides_are_reported() {
        use super::{apply_backup_location, Server};
        use serde_json::json;
        let root = crate::paths::TestDir::new("ambiguous-arkasm");
        let map = "TheIsland_WP";
        let first = root.join(map);
        let nested = first.join(map);
        std::fs::create_dir_all(&nested).unwrap();
        for dir in [&first, &nested] {
            std::fs::write(dir.join("TheIsland_WP_01.11.2026_10.00.00.zip"), b"old").unwrap();
        }
        for data in [
            json!({"OverrideDefaultBackupsLocation": true}),
            json!({"OverrideDefaultBackupsLocation": "maybe"}),
            json!({"OverrideDefaultBackupsLocation": true, "AltSaveDirectoryName": "../elsewhere"}),
            json!({"OverrideDefaultBackupsLocation": true, "AltSavedArksFolder": root.join("DifferentMap")}),
            json!({"OverrideDefaultBackupsLocation": true, "AltSaveDirectoryName": first}),
        ] {
            let mut server = Server {
                map: map.into(),
                ..Default::default()
            };
            assert!(apply_backup_location(&mut server, &data).is_err(), "{data}");
            assert!(server.backup_dir.is_empty());
        }
    }

    #[cfg(windows)]
    #[test]
    fn mapped_and_disconnected_backup_drives_skip_disk_probes() {
        use super::{remote_backup, Path};
        for (kind, remote) in [(0, true), (1, true), (3, false), (4, true)] {
            assert_eq!(
                remote_backup(Path::new(r"Z:\ASA Backups"), |letter| {
                    assert_eq!(letter, b'Z');
                    kind
                }),
                Ok(remote)
            );
        }
        assert_eq!(
            remote_backup(Path::new(r"\\backup.invalid\Ark Backups"), |_| unreachable!()),
            Ok(true)
        );
        for bad in [
            r"\\.\PhysicalDrive0",
            r"\\?\GLOBALROOT\Device",
            r"Z:\A\..\B",
            r"Z:Backups",
            r"Z:\A:NUL",
        ] {
            assert!(remote_backup(Path::new(bad), |_| 4).is_err(), "{bad}");
        }
    }
}
