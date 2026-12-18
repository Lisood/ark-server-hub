//! Import an install's downloaded mod copies without changing the destination until all
//! selected payloads are verified. Keep existing payloads and unrelated library records.
use super::*;
use serde_json::Value;
use std::collections::HashSet;
use std::io::{self, BufReader, Read, Write};
use std::path::{Component, Path};

const LIBRARY_LIMIT: u64 = 32 * 1024 * 1024;

pub(crate) fn import_list(server: &mut Server, list: &[(u64, String)], replace: bool) {
    if replace {
        server.clear_mods();
    }
    let mut known: HashSet<_> = server.mods.iter().copied().collect();
    for (id, name) in list.iter().filter(|(id, _)| *id > 0) {
        if known.insert(*id) {
            server.mods.push(*id);
            if !name.trim().is_empty() {
                server.mod_names.insert(*id, name.clone());
            }
        }
    }
}

/// Which mods of an imported list were off, passive or in dev mode.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ModMarks {
    pub off: HashSet<u64>,
    pub passive: HashSet<u64>,
    pub dev: HashSet<u64>,
}

pub(crate) enum ModImportSource {
    ListFile(PathBuf),
    Folder(PathBuf),
}

pub(crate) struct ModImportPreview {
    pub list: Vec<(u64, String)>,
    pub marks: ModMarks,
    pub source: Option<PathBuf>,
}

impl ModImportSource {
    pub(crate) fn inspect(self, server: &Server) -> Result<ModImportPreview, String> {
        match self {
            Self::ListFile(path) => {
                let (list, marks) = super::read_mod_list_file(&path).ok_or("That isn't a mod list file.")?;
                Ok(ModImportPreview { list, marks, source: None })
            }
            Self::Folder(picked) => {
                let folder = crate::import::find_root(&picked).ok_or("That folder doesn't hold an ARK server.")?;
                let dest = Path::new(&server.folder);
                if dest.is_absolute() && crate::paths::host::same_folder(dest, &folder) {
                    return Err("That's this server's own folder.".into());
                }
                let (root, list) = inspect_import(&folder)?;
                Ok(ModImportPreview {
                    list,
                    marks: ModMarks::default(),
                    source: Some(root),
                })
            }
        }
    }
}

#[cfg(test)]
impl ModMarks {
    pub(crate) fn of(server: &Server) -> Self {
        let set = |ids: &[u64]| ids.iter().copied().collect();
        Self {
            off: set(&server.disabled_mods),
            passive: set(&server.passive_mods),
            dev: set(&server.dev_mods),
        }
    }
}

/// As `import_list`, with the marks the mods it adds had. A mod already on the list keeps its own.
pub(crate) fn import_marked_list(server: &mut Server, list: &[(u64, String)], marks: &ModMarks, replace: bool) {
    let had: HashSet<u64> = if replace {
        HashSet::new()
    } else {
        server.mods.iter().copied().collect()
    };
    import_list(server, list, replace);
    for id in list.iter().map(|(id, _)| *id).filter(|id| *id > 0 && !had.contains(id)) {
        for (marked, marks) in [
            (&mut server.disabled_mods, &marks.off),
            (&mut server.passive_mods, &marks.passive),
            (&mut server.dev_mods, &marks.dev),
        ] {
            marked.retain(|other| *other != id);
            if marks.contains(&id) {
                marked.push(id);
            }
        }
    }
}

pub(crate) fn import_root(folder: &Path) -> Result<PathBuf, String> {
    if !folder.is_absolute() {
        return Err("Choose a full, absolute install folder before copying mod files.".into());
    }
    let root = crate::paths::host::resolve(folder)
        .map_err(|error| format!("The install folder {} couldn't be checked: {error}", folder.display()))?;
    if root.parent().is_none() || !root.is_dir() {
        return Err(format!("{} isn't an install folder", root.display()));
    }
    Ok(root)
}

fn inspect_import(folder: &Path) -> Result<(PathBuf, Vec<(u64, String)>), String> {
    let root = import_root(folder)?;
    let library = library_path(&in_folder(&root));
    branch(&root, &library, false).map_err(|error| format!("That mod library couldn't be used: {error}"))?;
    let read = read_library(&library).and_then(|bytes| parse_library(&bytes));
    let contents = read.map_err(|error| format!("That mod library couldn't be read: {error}"))?;
    let mut seen = HashSet::new();
    let list: Vec<_> = contents["installedMods"]
        .as_array()
        .expect("library was validated")
        .iter()
        .filter_map(|entry| {
            let id = project(entry).filter(|id| seen.insert(*id))?;
            let name = entry["details"]["name"].as_str().unwrap_or_default().to_string();
            Some((id, name))
        })
        .collect();
    if list.is_empty() {
        return Err("That server has no mods installed.".into());
    }
    Ok((root, list))
}

fn in_folder(root: &Path) -> Server {
    Server {
        folder: root.to_string_lossy().into_owned(),
        ..Server::default()
    }
}

#[cfg(windows)]
fn reparse(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    metadata.file_attributes() & 0x400 != 0
}

#[cfg(not(windows))]
fn reparse(metadata: &fs::Metadata) -> bool {
    metadata.file_type().is_symlink()
}

/// Descendants of the resolved install must be ordinary files and folders, not links or junctions
/// (even ones landing elsewhere in the same install). Missing destination parents may be created.
fn branch(root: &Path, path: &Path, directory: bool) -> io::Result<()> {
    let relative = path.strip_prefix(root).map_err(io::Error::other)?;
    let mut parts = relative.components().peekable();
    let mut at = root.to_path_buf();
    while let Some(part) = parts.next() {
        let Component::Normal(part) = part else {
            return Err(io::Error::other("a mod path climbs out of its install"));
        };
        at.push(part);
        match fs::symlink_metadata(&at) {
            Ok(metadata)
                if !reparse(&metadata)
                    && (if directory || parts.peek().is_some() {
                        metadata.is_dir()
                    } else {
                        metadata.is_file()
                    }) => {}
            Ok(_) => {
                return Err(io::Error::other(format!(
                    "{} is a link or isn't the expected kind of file",
                    at.display()
                )))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn read_library(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    fs::File::open(path)?.take(LIBRARY_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIBRARY_LIMIT {
        return Err(io::Error::other("the game's mod library is too large"));
    }
    Ok(bytes)
}

fn parse_library(bytes: &[u8]) -> io::Result<Value> {
    let wide = |bytes: &[u8], decode: fn([u8; 2]) -> u16| -> io::Result<Value> {
        if !bytes.len().is_multiple_of(2) {
            return Err(io::Error::other("the game's UTF-16 mod library ends mid-character"));
        }
        let words: Vec<_> = bytes.chunks_exact(2).map(|pair| decode([pair[0], pair[1]])).collect();
        let text = String::from_utf16(&words).map_err(io::Error::other)?;
        Ok(serde_json::from_str(&text)?)
    };
    let value: Value = if let Some(rest) = bytes.strip_prefix(b"\xff\xfe") {
        wide(rest, u16::from_le_bytes)?
    } else if let Some(rest) = bytes.strip_prefix(b"\xfe\xff") {
        wide(rest, u16::from_be_bytes)?
    } else {
        serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes))?
    };
    if !value["installedMods"].is_array() {
        return Err(io::Error::other("the game's mod library has no installedMods list"));
    }
    Ok(value)
}

fn project(entry: &Value) -> Option<u64> {
    entry["details"]["iD"].as_u64().filter(|id| *id > 0)
}

fn payload_name(record: &Value, id: u64) -> Option<&str> {
    let folder = library_payload_folder(record["pathOnDisk"].as_str()?)?;
    (mod_id_of(Path::new(folder)) == Some(id)).then_some(folder)
}

fn stage_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = fs::OpenOptions::new().create_new(true).write(true).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Stage exactly this payload. Missing/empty directories and anything not a regular file are
/// errors, as is a file that changes length or modification time while it's being copied.
fn stage_payload(from: &Path, to: &Path, depth: u8) -> io::Result<usize> {
    if depth >= 128 {
        return Err(io::Error::other("a mod payload is nested too deeply"));
    }
    fs::create_dir(to)?;
    let mut copied = 0;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let source = entry.path();
        let target = to.join(entry.file_name());
        let meta = fs::symlink_metadata(&source)?;
        if reparse(&meta) {
            return Err(io::Error::other(format!("{} is a link", source.display())));
        }
        if meta.is_dir() {
            copied += stage_payload(&source, &target, depth + 1)?;
        } else if meta.is_file() {
            let mut source = fs::File::open(&source)?;
            let mut target = fs::OpenOptions::new().create_new(true).write(true).open(&target)?;
            let modified = meta.modified()?;
            if io::copy(&mut source, &mut target)? != meta.len() || source.metadata()?.modified()? != modified {
                return Err(io::Error::other(format!("{} changed during the copy", entry.path().display())));
            }
            target.set_modified(modified)?;
            target.sync_all()?;
            copied += 1;
        } else {
            return Err(io::Error::other(format!("{} isn't a regular file", source.display())));
        }
    }
    Ok(copied)
}

/// An existing payload may be reused if it is identical, but never overwritten: another profile
/// or an old library entry may still need it, including after an interruption.
fn same_payload(existing: &Path, staged: &Path) -> io::Result<bool> {
    let mut count = 0;
    for entry in fs::read_dir(staged)? {
        let entry = entry?;
        let path = existing.join(entry.file_name());
        let Ok(meta) = fs::symlink_metadata(&path) else { return Ok(false) };
        if reparse(&meta) {
            return Ok(false);
        }
        if entry.file_type()?.is_dir() {
            if !meta.is_dir() || !same_payload(&path, &entry.path())? {
                return Ok(false);
            }
        } else if !meta.is_file() || meta.len() != entry.metadata()?.len() || !same_bytes(&path, &entry.path())? {
            return Ok(false);
        }
        count += 1;
    }
    for entry in fs::read_dir(existing)? {
        entry?;
        if count == 0 {
            return Ok(false);
        }
        count -= 1;
    }
    Ok(count == 0)
}

fn same_bytes(a: &Path, b: &Path) -> io::Result<bool> {
    use std::io::BufRead;
    let mut a = BufReader::new(fs::File::open(a)?);
    let mut b = BufReader::new(fs::File::open(b)?);
    loop {
        let (left, right) = (a.fill_buf()?, b.fill_buf()?);
        let n = left.len().min(right.len());
        if n == 0 {
            return Ok(left.len() == right.len());
        }
        if left[..n] != right[..n] {
            return Ok(false);
        }
        a.consume(n);
        b.consume(n);
    }
}

struct Stage {
    folder: PathBuf,
    placed: Vec<PathBuf>,
    /// Do not touch live payloads after library publication until the previous library is restored.
    library_published: bool,
    keep: bool,
}

impl Drop for Stage {
    fn drop(&mut self) {
        if !self.library_published {
            for path in self.placed.iter().rev() {
                if let Err(error) = fs::remove_dir_all(path) {
                    crate::engine::write_app_log(
                        "app",
                        &format!("An unrecorded mod import copy at {} could not be removed: {error}", path.display()),
                    );
                }
            }
        }
        if !self.keep {
            if let Err(error) = fs::remove_dir_all(&self.folder) {
                crate::engine::write_app_log(
                    "app",
                    &format!(
                        "The mod import staging folder {} could not be removed: {error}",
                        self.folder.display()
                    ),
                );
            }
        }
    }
}

const STAGE: &str = ".hub-mod-import-";

/// Clears the staging folders imports cut off by a crash left in `dest`, but not one holding the library
/// as it was before, which is a kept recovery set.
fn clear_left_stages(dest: &Path) {
    let ours = |name: &str| {
        name.strip_prefix(STAGE)
            .is_some_and(|id| id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    };
    for entry in fs::read_dir(dest).into_iter().flatten().flatten() {
        let path = entry.path();
        if entry.file_name().to_str().is_some_and(ours)
            && entry.file_type().is_ok_and(|kind| kind.is_dir())
            && fs::symlink_metadata(path.join("library.previous")).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        {
            let _ = fs::remove_dir_all(path);
        }
    }
}

/// Only call with the destination profile and all siblings held for file work.
/// `save_list` publishes the destination's profile change or leaves it alone.
/// A mod with no files in the source, or with other files already here, is left for the game to fetch:
/// returns how many. The list still holds them.
pub(crate) fn copy_installed(
    source: &Path,
    dest: &Path,
    list: &[(u64, String)],
    save_list: impl FnOnce() -> io::Result<()>,
) -> Result<usize, String> {
    let source = import_root(source)?;
    let dest = import_root(dest)?;
    let overlap = crate::paths::Real::of(&source)
        .and_then(|a| Ok(a.overlaps(&crate::paths::Real::of(&dest)?)))
        .map_err(|error| error.to_string())?;
    if overlap {
        return Err("Choose a different, separate install to copy the mods from.".into());
    }
    copy_installed_at(&source, &dest, list, save_list)
        .map_err(|error| format!("Could not import the mod files: {error}. The list alone can still be imported, without the files"))
}

fn copy_installed_at(source: &Path, dest: &Path, list: &[(u64, String)], save_list: impl FnOnce() -> io::Result<()>) -> io::Result<usize> {
    let (from, to) = (in_folder(source), in_folder(dest));
    let (from_mods, to_mods) = (from.mods_dir(), to.mods_dir());
    let (from_library, to_library) = (library_path(&from), library_path(&to));
    for (root, path, directory) in [
        (source, &from_mods, true),
        (source, &from_library, false),
        (dest, &to_mods, true),
        (dest, &to_library, false),
    ] {
        branch(root, path, directory)?;
    }
    let source_bytes = read_library(&from_library)?;
    let mut source_library = parse_library(&source_bytes)?;
    let before = match read_library(&to_library) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let mut library = match &before {
        Some(bytes) => parse_library(bytes)?,
        None => serde_json::json!({"installedMods":[]}),
    };
    let entries = library["installedMods"].as_array_mut().expect("library was validated");
    let selected: HashSet<_> = list.iter().map(|(id, _)| *id).collect();
    if selected.is_empty() || selected.contains(&0) {
        return Err(io::Error::other("no valid mod IDs were selected"));
    }
    clear_left_stages(dest);
    let folder = dest.join(format!("{STAGE}{}", crate::config::new_id()));
    fs::create_dir(&folder)?;
    let mut stage = Stage {
        folder,
        placed: Vec::new(),
        library_published: false,
        keep: false,
    };
    let mut prepared = Vec::new();
    let mut skipped = 0;
    let mut seen = HashSet::new();
    let source_entries = source_library["installedMods"].as_array_mut().expect("library was validated");
    for record in std::mem::take(source_entries) {
        let Some(id) = project(&record).filter(|id| selected.contains(id)) else {
            continue;
        };
        let name = payload_name(&record, id)
            .filter(|_| seen.insert(id))
            .ok_or_else(|| io::Error::other(format!("mod {id} has an invalid or duplicate payload path")))?;
        let (from_path, to_path) = (from_mods.join(name), to_mods.join(name));
        branch(source, &from_path, true)?;
        branch(dest, &to_path, true)?;
        // The game leaves records of mods whose folder has gone.
        if fs::symlink_metadata(&from_path).is_err_and(|error| error.kind() == io::ErrorKind::NotFound) {
            skipped += 1;
            continue;
        }
        let staged = stage.folder.join(id.to_string());
        let files = stage_payload(&from_path, &staged, 0).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("mod {id}'s files at {} couldn't be read: {error}", from_path.display()),
            )
        })?;
        if files == 0 {
            skipped += 1;
            continue;
        }
        match fs::symlink_metadata(&to_path) {
            Ok(_) if same_payload(&to_path, &staged)? => {}
            Ok(_) => {
                skipped += 1;
                continue;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => prepared.push((staged, to_path)),
            Err(error) => return Err(error),
        }
        entries.retain(|entry| project(entry) != Some(id));
        entries.push(record);
    }
    // Those the source's library no longer has.
    skipped += selected.len() - seen.len();
    if read_library(&from_library)? != source_bytes {
        return Err(io::Error::other(
            "the source library changed during the copy; wait for downloads to finish and try again",
        ));
    }
    let next = stage.folder.join("library.new");
    let previous = stage.folder.join("library.previous");
    stage_file(&next, &serde_json::to_vec(&library)?)?;
    if let Some(bytes) = &before {
        stage_file(&previous, bytes)?;
    }
    branch(dest, &to_mods, true)?;
    branch(dest, &to_library, false)?;
    let still_before = match read_library(&to_library) {
        Ok(bytes) => before.as_ref() == Some(&bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => before.is_none(),
        Err(error) => return Err(error),
    };
    if !still_before {
        return Err(io::Error::other(
            "the destination library changed during the copy; try again with the server stopped",
        ));
    }
    fs::create_dir_all(&to_mods)?;
    fs::create_dir_all(to_library.parent().expect("library has a parent"))?;
    for (staged, target) in prepared {
        // Windows directory rename never replaces an existing directory.
        fs::rename(&staged, &target)?;
        stage.placed.push(target);
    }
    fs::rename(&next, &to_library)?;
    stage.library_published = true;
    stage.keep = true; // Keep recovery data if settings publication unwinds.
    if let Err(error) = save_list() {
        let restored = if before.is_some() {
            fs::rename(&previous, &to_library)
        } else {
            fs::remove_file(&to_library)
        };
        return match restored {
            Ok(()) => {
                stage.library_published = false;
                stage.keep = false;
                Err(io::Error::other(format!("the settings couldn't be saved; the mod library was restored: {error}")))
            }
            Err(restore) => {
                Err(io::Error::other(format!("the settings couldn't be saved ({error}), and the prior mod library couldn't be restored ({restore}). Verified payloads were kept; recovery files are in {}", stage.folder.display())))
            }
        };
    }
    stage.keep = false;
    Ok(skipped)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!("hub-mod-import-{}", crate::config::new_id())))
        }

        fn server(&self, name: &str, records: Value) -> Server {
            let server = Server {
                folder: self.0.join(name).to_string_lossy().into_owned(),
                ..Server::default()
            };
            fs::create_dir_all(server.mods_dir()).unwrap();
            let library = library_path(&server);
            fs::create_dir_all(library.parent().unwrap()).unwrap();
            fs::write(library, serde_json::to_vec(&records).unwrap()).unwrap();
            server
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn record(id: u64, file: u64, label: &str) -> Value {
        serde_json::json!({"details": {"iD": id, "name": label}, "pathOnDisk": format!("83374/{id}_{label}"), "installedFile": {"iD": file}})
    }

    fn write_payload(server: &Server, name: &str, bytes: &[u8]) {
        let dir = server.mods_dir().join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("mod.pak"), bytes).unwrap();
    }

    #[test]
    fn add_and_replace_publish_selected_records_without_erasing_unrelated_install_records() {
        for replace in [false, true] {
            let f = Fixture::new();
            let mut selected = record(1, 8, "New");
            if replace {
                selected["pathOnDisk"] = r"83374\1_New".into();
            }
            let source = f.server(
                "source",
                serde_json::json!({"installedMods": [selected, record(3, 11, "NotSelected")]}),
            );
            let mut dest = f.server(
                "dest",
                serde_json::json!({"keep": true, "installedMods": [record(2, 9, "Existing")]}),
            );
            dest.mods = vec![2];
            write_payload(&source, "1_New", b"new payload");
            write_payload(&dest, "2_Existing", b"existing payload");
            let modified = std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
            fs::File::options()
                .write(true)
                .open(source.mods_dir().join("1_New").join("mod.pak"))
                .unwrap()
                .set_modified(modified)
                .unwrap();
            let list = [(1, "New".to_string())];
            let folder = dest.folder.clone();
            copy_installed(Path::new(&source.folder), Path::new(&folder), &list, || {
                let payload = dest.mods_dir().join("1_New").join("mod.pak");
                assert_eq!(fs::read(&payload)?.as_slice(), b"new payload");
                assert_eq!(fs::metadata(payload)?.modified()?, modified);
                let installed = installed_files(&dest).map_err(io::Error::other)?;
                assert_eq!(
                    (installed.get(&1).map(|m| m.file), installed.get(&2).map(|m| m.file)),
                    (Some(8), Some(9))
                );
                assert!(!installed.contains_key(&3));
                import_list(&mut dest, &list, replace);
                Ok(())
            })
            .unwrap();
            assert_eq!(dest.mods, if replace { vec![1] } else { vec![2, 1] });
            assert!(parse_library(&read_library(&library_path(&dest)).unwrap()).unwrap()["keep"]
                .as_bool()
                .unwrap());
        }
    }

    #[test]
    fn missing_payload_conflicting_payload_or_failed_save_preserves_previous_records() {
        let f = Fixture::new();
        let source = f.server(
            "source",
            serde_json::json!({"installedMods": [record(1, 8, "New"), record(2, 11, "Missing")]}),
        );
        let dest = f.server("dest", serde_json::json!({"installedMods": [record(1, 5, "Old")]}));
        let library = library_path(&dest);
        let original = fs::read(&library).unwrap();
        let (src, dst) = (Path::new(&source.folder), Path::new(&dest.folder));
        write_payload(&source, "1_New", b"new payload");
        write_payload(&dest, "1_Old", b"old payload");
        let first = [(1, "New".to_string())];
        // Alone, neither a missing folder nor one with other files here changes anything.
        let missing = [(2, "Missing".to_string())];
        assert_eq!(copy_installed(src, dst, &missing, || Ok(())), Ok(1));
        assert_eq!(
            parse_library(&fs::read(&library).unwrap()).unwrap(),
            parse_library(&original).unwrap()
        );
        write_payload(&dest, "1_New", b"different!!");
        assert_eq!(copy_installed(src, dst, &first, || Ok(())), Ok(1));
        assert_eq!(
            fs::read(dest.mods_dir().join("1_New").join("mod.pak")).unwrap().as_slice(),
            b"different!!"
        );
        assert_eq!(
            parse_library(&fs::read(&library).unwrap()).unwrap(),
            parse_library(&original).unwrap()
        );
        fs::write(&library, &original).unwrap();
        fs::remove_dir_all(dest.mods_dir().join("1_New")).unwrap();
        let error = copy_installed(src, dst, &first, || Err(io::Error::other("settings write failed"))).unwrap_err();
        assert!(error.contains("library was restored"), "{error}");
        assert_eq!(fs::read(&library).unwrap(), original);
        assert!(!dest.mods_dir().join("1_New").exists());
        assert!(dest.mods_dir().join("1_Old").is_dir());
    }

    #[test]
    fn mod09_a_mod_with_no_files_or_another_copy_there_is_skipped_and_the_rest_come() {
        let f = Fixture::new();
        let source = f.server("source", serde_json::json!({"installedMods": [record(1, 8, "New"), record(2, 11, "Missing"), record(3, 12, "Other"), record(4, 13, "Empty")]}));
        fs::create_dir_all(source.mods_dir().join("4_Empty")).unwrap();
        let dest = f.server("dest", serde_json::json!({"installedMods": [record(3, 5, "Other")]}));
        let (src, dst) = (Path::new(&source.folder), Path::new(&dest.folder));
        write_payload(&source, "1_New", b"new payload");
        write_payload(&source, "3_Other", b"theirs");
        write_payload(&dest, "3_Other", b"mine!!");
        // 4 has an empty folder, and 5 is no longer in the source's library.
        let list = [
            (1, "New".to_string()),
            (2, "Missing".to_string()),
            (3, "Other".to_string()),
            (4, "Empty".to_string()),
            (5, "Gone".to_string()),
        ];
        let mut saved = false;
        assert_eq!(
            copy_installed(src, dst, &list, || {
                saved = true;
                Ok(())
            }),
            Ok(4)
        );
        assert!(saved, "the whole list is still taken");
        assert_eq!(fs::read(dest.mods_dir().join("1_New").join("mod.pak")).unwrap(), b"new payload");
        assert_eq!(fs::read(dest.mods_dir().join("3_Other").join("mod.pak")).unwrap(), b"mine!!");
        let installed = installed_files(&dest).unwrap();
        assert_eq!(
            (
                installed.get(&1).map(|m| m.file),
                installed.get(&2).map(|m| m.file),
                installed.get(&3).map(|m| m.file)
            ),
            (Some(8), None, Some(5)),
            "its own record stays with its own copy"
        );
    }

    #[test]
    fn pri206_a_folder_left_by_an_import_cut_off_is_cleared_by_the_next() {
        let f = Fixture::new();
        let source = f.server("source", serde_json::json!({"installedMods": [record(1, 8, "New")]}));
        let dest = f.server("dest", serde_json::json!({"installedMods": []}));
        let (src, dst) = (Path::new(&source.folder), Path::new(&dest.folder));
        write_payload(&source, "1_New", b"new payload");
        let (left, kept, theirs) = (
            dst.join(".hub-mod-import-0123456789abcdef"),
            dst.join(".hub-mod-import-fedcba9876543210"),
            dst.join(".hub-mod-import-notes"),
        );
        for folder in [&left, &kept, &theirs] {
            fs::create_dir(folder).unwrap();
            fs::write(folder.join("x"), "x").unwrap();
        }
        fs::write(kept.join("library.previous"), "{}").unwrap();
        copy_installed(src, dst, &[(1, "New".to_string())], || Ok(())).unwrap();
        assert!(!left.exists());
        assert!(kept.join("library.previous").is_file(), "a kept recovery set stays");
        assert!(theirs.is_dir(), "someone else's folder");
    }

    #[test]
    fn redirected_mod_destination_and_invalid_payload_path_never_get_written() {
        let f = Fixture::new();
        let mut invalid = record(1, 8, "New");
        invalid["pathOnDisk"] = r"83374\../1_escape".into();
        let source = f.server("source", serde_json::json!({"installedMods": [invalid]}));
        let dest = f.server("dest", serde_json::json!({"installedMods": []}));
        let (src, dst) = (Path::new(&source.folder), Path::new(&dest.folder));
        let list = [(1, "New".to_string())];
        let no_commit = || -> io::Result<()> { panic!("must not publish") };
        assert!(copy_installed(src, dst, &list, no_commit).unwrap_err().contains("invalid"));
        for invalid in [Path::new(""), Path::new("relative")] {
            assert!(copy_installed(src, invalid, &list, no_commit).unwrap_err().contains("absolute"));
        }
        let outside = f.0.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::remove_dir(dest.mods_dir()).unwrap();
        if crate::paths::junction(&dest.mods_dir(), &outside) {
            assert!(copy_installed(src, dst, &list, no_commit).unwrap_err().contains("link"));
            assert_eq!(fs::read_dir(outside).unwrap().count(), 0);
            fs::remove_dir(dest.mods_dir()).unwrap();
        }
    }
}
