//! Open the selected backup on the worker. The transport reads this handle, never a reopened path.
use crate::{backup, config, paths};
use std::fs::File;
use std::io::{self, Read, Seek};
use std::path::{Component, Path};

const UNAVAILABLE: &str = "The backup is missing, linked, in use or no longer in its original folder. Refresh the list and try again.";
const NOT_WORLD: &str = "Select a complete world backup made by this Hub for this server and map.";
const NOT_HUB: &str = "Select a readable Hub settings history copy.";

/// Accept only an immediate child of a trusted directory. Open the reconstructed name so that
/// alternate path spellings, parent components and Windows alternate streams never reach the OS.
fn selected<'a>(dir: &Path, path: &'a Path) -> Result<&'a str, String> {
    let name = path.file_name().and_then(|s| s.to_str()).ok_or(UNAVAILABLE)?;
    if !dir.is_absolute()
        || dir.components().any(|part| part == Component::ParentDir)
        || path.as_os_str() != dir.join(name).as_os_str()
        || !paths::valid_transfer_component(name)
    {
        return Err(UNAVAILABLE.into());
    }
    Ok(name)
}

fn open(dir: &Path, name: &str) -> io::Result<File> {
    open_checked(dir, name, false)
}

pub(super) fn downloaded(path: &Path) -> Result<File, String> {
    let dir = path.parent().ok_or(UNAVAILABLE)?;
    open(dir, selected(dir, path)?).map_err(|_| UNAVAILABLE.into())
}

/// Capture the current contents without preventing update or rotation of active logs.
/// Callers must reject changes during the copy.
pub(super) fn open_live(dir: &Path, name: &str) -> io::Result<File> {
    open_checked(dir, name, true)
}

#[cfg(target_os = "linux")]
fn open_checked(dir: &Path, name: &str, _live: bool) -> io::Result<File> {
    use std::os::{fd::AsFd, unix::fs::MetadataExt};
    let folder = crate::state_dirs::open_dir_no_symlinks(dir)?;
    let file = crate::linux::fs::open_regular(folder.as_fd(), Path::new(name))?;
    if file.metadata()?.nlink() != 1 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

#[cfg(windows)]
fn open_checked(dir: &Path, name: &str, live: bool) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    // Hold each ordinary parent against renaming until the file is open. Opening with
    // OPEN_REPARSE_POINT ensures the inspection applies to the link itself.
    let mut held = Vec::new();
    let mut cursor = std::path::PathBuf::new();
    for part in dir.components() {
        cursor.push(part);
        if let Component::Normal(_) = part {
            let folder = File::options()
                .access_mode(0x80) // FILE_READ_ATTRIBUTES
                .custom_flags(0x0200_0000 | 0x0020_0000) // BACKUP_SEMANTICS | OPEN_REPARSE_POINT
                .share_mode(1 | 2) // FILE_SHARE_READ | FILE_SHARE_WRITE
                .open(&cursor)?;
            let meta = folder.metadata()?;
            if !meta.is_dir() || paths::is_reparse(&meta) {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            held.push(folder);
        }
    }
    let path = dir.join(name);
    if live {
        let file = crate::ini::open_regular(&path)?;
        if paths::is_linked_file(&path)? || paths::FileId::of(&file)? != paths::FileId::of(&crate::ini::open_regular(&path)?)? {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        return Ok(file);
    }
    let _pinned = crate::ini::open_for_verification(&path)?;
    if paths::is_linked_file(&path)? {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // Let retention remove an old copy during a slow transfer. The handle still reads exactly
    // that file, and no writer can modify it. Keep the original name pinned through this open.
    File::options()
        .read(true)
        .custom_flags(0x0020_0000)
        .share_mode(1 | 4) // FILE_SHARE_READ | FILE_SHARE_DELETE
        .open(&path)
}

pub(crate) fn world_at(dir: &Path, map: &str, endpoint: &str, path: &Path) -> Result<File, String> {
    if !config::single_folder(map) || endpoint.is_empty() {
        return Err(NOT_WORLD.into());
    }
    let name = selected(dir, path)?;
    if !matches!(backup::own_file(name, map), Some((_, true))) {
        return Err(NOT_WORLD.into());
    }
    let mut file = paths::host::within_backup_root(dir, false, || open(dir, name)).map_err(|_| UNAVAILABLE)?;
    let mut zip = backup::checked_zip(file.try_clone().map_err(|_| UNAVAILABLE)?).map_err(|_| NOT_WORLD)?;
    if backup::owner_of(zip.comment()) != Some(endpoint) {
        return Err(NOT_WORLD.into());
    }
    // Scan the central directory only. Reading every world again over a network share would
    // defeat bandwidth limits. The writer already verifies the world's CRC before publication.
    let world = format!("{map}.ark");
    let mut found = None;
    for name in zip.file_names() {
        let name = name.map_err(|_| NOT_WORLD)?;
        if !name.split(['/', '\\']).all(paths::valid_transfer_component) {
            return Err(NOT_WORLD.into());
        }
        if name.eq_ignore_ascii_case(&world) && found.replace(name.into_owned()).is_some() {
            return Err(NOT_WORLD.into());
        }
    }
    {
        let entry = zip.by_name(&found.ok_or(NOT_WORLD)?).map_err(|_| NOT_WORLD)?;
        if !entry.is_file() || entry.size() == 0 {
            return Err(NOT_WORLD.into());
        }
    }
    file.rewind().map_err(|_| UNAVAILABLE)?;
    Ok(file)
}

pub(crate) fn hub(path: &Path) -> Result<File, String> {
    history(&config::path().with_file_name(config::COPIES_FOLDER), path)
}

fn history(dir: &Path, path: &Path) -> Result<File, String> {
    let name = selected(dir, path)?;
    config::stamped(name, "config-").ok_or(NOT_HUB)?;
    let mut file = open(dir, name).map_err(|_| UNAVAILABLE)?;
    let size = file.metadata().map_err(|_| UNAVAILABLE)?.len();
    if size >= config::MAX_SETTINGS {
        return Err(NOT_HUB.into());
    }
    let mut bytes = Vec::new();
    file.by_ref().take(size).read_to_end(&mut bytes).map_err(|_| UNAVAILABLE)?;
    if bytes.len() as u64 != size {
        return Err(UNAVAILABLE.into());
    }
    let text = settings_text(bytes)?;
    // Config defaults let unrelated JSON objects deserialize. Require the server list explicitly.
    #[derive(serde::Deserialize)]
    struct Snapshot {
        #[serde(rename = "servers")]
        _servers: Vec<serde::de::IgnoredAny>,
    }
    serde_json::from_str::<Snapshot>(&text).map_err(|_| NOT_HUB)?;
    serde_json::from_str::<config::Config>(&text).map_err(|_| NOT_HUB)?;
    file.rewind().map_err(|_| UNAVAILABLE)?;
    Ok(file)
}

pub(super) fn settings_text(bytes: Vec<u8>) -> Result<String, &'static str> {
    let mut text = if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff]) {
        crate::ini::decode_checked(&bytes).map_err(|_| NOT_HUB)?
    } else {
        String::from_utf8(bytes).map_err(|_| NOT_HUB)?
    };
    if text.starts_with('\u{feff}') {
        text.remove(0);
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::Write};

    fn world(server: &config::Server, path: &Path) -> Result<File, String> {
        world_at(&server.backups_dir(), &server.map, &server.endpoint, path)
    }

    fn archive(path: &Path, owner: Option<&str>, entries: &[(&str, &[u8])]) {
        let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
        if let Some(owner) = owner {
            zip.set_comment(format!("ArkServerHub backup v1 owner={owner}")).unwrap();
        }
        for &(name, data) in entries {
            zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(data).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn world_requires_the_owning_profile_and_a_complete_current_map_in_the_right_folder() {
        let root = paths::TestDir::new("hub-offsite-world");
        let server = config::Server {
            folder: root.display().to_string(),
            endpoint: "owner".into(),
            map: "Island_WP".into(),
            ..Default::default()
        };
        let dir = server.backups_dir();
        fs::create_dir_all(&dir).unwrap();
        let name = "Island_WP_25.11.2026_13.04.00_Manual.zip";
        let path = dir.join(name);
        let good: &[(&str, &[u8])] = &[
            ("island_WP.ark", b"world"),
            ("nested/file", b"other"),
            ("Elsewhere.ark", b"secondary"),
        ];
        archive(&path, Some("owner"), good);
        let mut bytes = Vec::new();
        world(&server, &path).unwrap().read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, fs::read(&path).unwrap());
        for bad in [
            "Island_WP_Incomplete_25.11.2026_13.04.00.zip",
            "Island_WP_25.11.2026_13.04.00.2.part",
            "Import.zip",
        ] {
            fs::copy(&path, dir.join(bad)).unwrap();
            assert!(world(&server, &dir.join(bad)).is_err());
        }
        let outside = root.join(name);
        fs::copy(&path, &outside).unwrap();
        assert!(world(&server, &outside).is_err());
        fs::create_dir(dir.join("child")).unwrap();
        assert!(world(&server, &dir.join("child").join("..").join(name)).is_err());
        for owner in [Some("other"), None] {
            archive(&path, owner, good);
            assert!(world(&server, &path).is_err());
        }
        for bad in ["nested/Island_WP.ark", "Other.ark", "../Island_WP.ark"] {
            archive(&path, Some("owner"), &[(bad, b"world")]);
            assert!(world(&server, &path).is_err());
        }
        archive(&path, Some("owner"), &[("Island_WP.ark", b"")]);
        assert!(world(&server, &path).is_err());
        archive(&path, Some("owner"), &[("Island_WP.ark", b"world"), ("../secret", b"hidden")]);
        assert!(world(&server, &path).is_err());
    }

    #[test]
    fn hub_only_reads_a_dated_history_copy_and_returns_original_bytes() {
        let root = paths::TestDir::new("hub-offsite-history");
        let dir = root.join(config::COPIES_FOLDER);
        fs::create_dir_all(&dir).unwrap();
        let name = "config-20260131-122314-2.json";
        let path = dir.join(name);
        let bytes = br#"{"servers":[]}"#;
        for wrong in [root.join(name), dir.join("config.json"), dir.join("config-20260131-122314-1.json")] {
            fs::write(&wrong, bytes).unwrap();
            assert!(history(&dir, &wrong).is_err());
        }
        for bad in ["{}", "[]", r#"{"servers":[null]}"#, "private-value"] {
            fs::write(&path, bad).unwrap();
            assert_eq!(history(&dir, &path).unwrap_err(), NOT_HUB);
        }
        fs::write(&path, bytes).unwrap();
        let mut saved = Vec::new();
        history(&dir, &path).unwrap().read_to_end(&mut saved).unwrap();
        assert_eq!(saved, bytes);
        fs::hard_link(&path, root.join("another.json")).unwrap();
        assert_eq!(history(&dir, &path).unwrap_err(), UNAVAILABLE);
    }

    #[test]
    fn history_rejects_an_ancestor_link() {
        let root = paths::TestDir::new("hub-offsite-linked");
        let real = root.join("real");
        let link = root.join("link");
        fs::create_dir_all(real.join(config::COPIES_FOLDER)).unwrap();
        let name = "config-20260131-122314.json";
        fs::write(real.join(config::COPIES_FOLDER).join(name), br#"{"servers":[]}"#).unwrap();
        #[cfg(windows)]
        if !paths::junction(&link, &real) {
            return;
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let dir = link.join(config::COPIES_FOLDER);
        assert_eq!(history(&dir, &dir.join(name)).unwrap_err(), UNAVAILABLE);
    }
}
