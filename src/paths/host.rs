//! Host filesystem path comparison for Windows and Linux. Windows ignores case, the slash style and
//! the `\\?\` prefix. Linux compares components as bytes, never changes case or separators, and
//! refuses a path with a `..` component or NUL before resolving it.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[cfg(windows)]
use std::path::absolute;

#[cfg(target_os = "linux")]
fn validate(path: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    use std::path::Component;

    if path.as_os_str().as_bytes().contains(&0) || path.components().any(|part| part == Component::ParentDir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "host path contains a parent component or NUL",
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn absolute(path: &Path) -> io::Result<PathBuf> {
    validate(path)?;
    std::path::absolute(path)
}

#[cfg(windows)]
pub(crate) fn missing(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound || matches!(error.raw_os_error(), Some(3 | 15 | 21 | 53 | 67 | 123 | 161))
}

#[cfg(target_os = "linux")]
pub(crate) fn missing(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
}

/// The physical path, with every junction and link followed. A path that doesn't exist yet is the
/// physical path of the deepest folder of it that does, with the rest added, as that's where it
/// would be made. A link whose target is gone is an error, as nothing can tell where it would lead.
pub(crate) fn resolve(path: &Path) -> io::Result<PathBuf> {
    let full = absolute(path)?;
    let mut tail = Vec::new();
    let mut at = full.as_path();
    loop {
        match fs::canonicalize(at) {
            Ok(real) => {
                if !tail.is_empty() && !fs::metadata(&real)?.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::NotADirectory,
                        format!("{} is not a folder", at.display()),
                    ));
                }
                return Ok(tail.iter().rev().fold(real, |path, part| path.join(part)));
            }
            Err(error) if !missing(&error) => return Err(error),
            Err(_) if fs::symlink_metadata(at).is_ok() => {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("{} leads to a folder that isn't there", at.display()),
                ));
            }
            Err(_) => {}
        }
        match (at.parent(), at.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_os_string());
                at = parent;
            }
            // A missing drive or share leaves only the written path.
            _ => return Ok(full),
        }
    }
}

/// Whether any of `path` is on disk now. A path on a drive or share that isn't there resolves only
/// as written, which says nothing of where it leads once it's back.
#[cfg(windows)]
pub(crate) fn reachable(path: &Path) -> bool {
    std::path::absolute(path).is_ok_and(|full| full.ancestors().any(|folder| fs::symlink_metadata(folder).is_ok()))
}

/// Stricter than Windows. A path in a recorded root (see `within_backup_root`) is reachable only
/// while that root's marker and filesystem check out, so an empty mount point left in place fails,
/// and then any depth not made yet below it passes. Otherwise the folder is there, or is a name not
/// made yet in a folder that is, or the nearest folder of it that is there lies on the same mount as
/// a recorded root that checks out, so no absent mount can sit in between. Any other existing
/// ancestor could be on the root filesystem while the expected mount is absent, and a link stays
/// behind when the volume it points into is gone.
#[cfg(target_os = "linux")]
pub(crate) fn reachable(path: &Path) -> bool {
    if validate(path).is_err() {
        return false;
    }
    let Ok(roots) = recorded_roots() else {
        return false;
    };
    let present = match fs::symlink_metadata(path) {
        Ok(_) => Some(fs::metadata(path).is_ok()),
        Err(error) if missing(&error) => None,
        Err(_) => return false,
    };
    if !roots.is_empty() {
        let Ok(real) = resolve(path) else {
            return false;
        };
        if let Some((root, identity)) = roots.covering(&real) {
            return present != Some(false) && crate::linux::roots::with_root(&root, &identity, |_| Ok(())).is_ok();
        }
    }
    match present {
        Some(present) => present,
        None => {
            path.parent()
                .is_some_and(|parent| fs::metadata(parent).is_ok_and(|meta| meta.is_dir()))
                || (!roots.is_empty() && on_checked_mount(path, &roots))
        }
    }
}

/// The recorded roots, read from the data folder. Tests see only roots of a test that set a file.
#[cfg(target_os = "linux")]
fn recorded_roots() -> io::Result<crate::linux::roots::Registry> {
    match roots_file() {
        Some(file) => crate::linux::roots::Registry::load(&file),
        None => Ok(crate::linux::roots::Registry::default()),
    }
}

#[cfg(target_os = "linux")]
const ROOTS_FILE: &str = "root-identities.json";

#[cfg(all(test, target_os = "linux"))]
thread_local! {
    pub(crate) static TEST_ROOTS_FILE: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(target_os = "linux")]
fn roots_file() -> Option<PathBuf> {
    if cfg!(test) {
        test_roots_file()
    } else {
        Some(crate::config::data_dir().join(ROOTS_FILE))
    }
}

#[cfg(all(test, target_os = "linux"))]
fn test_roots_file() -> Option<PathBuf> {
    TEST_ROOTS_FILE.with(|file| file.borrow().clone())
}

#[cfg(all(not(test), target_os = "linux"))]
fn test_roots_file() -> Option<PathBuf> {
    None
}

/// Whether the nearest existing folder of the missing `path` is on the mount of a recorded root
/// that checks out now, being that root's folder, inside it or a folder holding it.
#[cfg(target_os = "linux")]
fn on_checked_mount(path: &Path, roots: &crate::linux::roots::Registry) -> bool {
    use std::os::fd::AsFd;
    let Ok(real) = resolve(path) else {
        return false;
    };
    let Some(nearest) = real.ancestors().find(|at| fs::symlink_metadata(at).is_ok()) else {
        return false;
    };
    let Ok(nearest_id) = fs::File::open(nearest).and_then(|dir| crate::linux::fs::identity(dir.as_fd())) else {
        return false;
    };
    roots.roots().any(|(root, identity)| {
        (root.starts_with(nearest) || nearest.starts_with(root))
            && crate::linux::roots::with_root(root, &identity, |held| Ok(crate::linux::fs::identity(held)?.same_mount(nearest_id)))
                .unwrap_or(false)
    })
}

/// One record at a time, so two backups can't each drop the other's new root.
#[cfg(target_os = "linux")]
static ROOTS_BUSY: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Runs a backup job that writes to, moves out of or prunes `folder`. When a recorded root holds
/// it, the root's marker and filesystem must check out first and its mount must be the same after,
/// or nothing runs and the job fails as "root not available", as for a backup disk that isn't
/// mounted. When none holds it and `record` is set, the folder, which the job made, is recorded as
/// a root after the job. A filesystem without a UUID, as tmpfs or overlay, is not recorded.
/// Does disk I/O, so never call it under the settings lock.
#[cfg(target_os = "linux")]
pub(crate) fn within_backup_root<T>(folder: &Path, record: bool, job: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let Some(file) = roots_file() else {
        return job();
    };
    let real = resolve(folder)?;
    let found = crate::linux::roots::Registry::load(&file)?.covering(&real);
    if let Some((root, identity)) = found {
        return crate::linux::roots::with_root(&root, &identity, |_| job());
    }
    let done = job()?;
    if record {
        let _one = crate::engine::lock(&ROOTS_BUSY);
        let recorded = resolve(folder).and_then(|real| {
            let mut roots = crate::linux::roots::Registry::load(&file)?;
            if roots.covering(&real).is_some() {
                return Ok(());
            }
            let identity = crate::linux::roots::register_path(&real)?;
            roots.insert(&real, &identity);
            crate::config::atomic_write(&file, &roots.to_json()?)
        });
        if let Err(error) = recorded {
            if error.kind() != io::ErrorKind::NotFound {
                crate::engine::write_app_log(
                    "app",
                    &format!(
                        "{} wasn't recorded as a backup root, so a missing disk there isn't caught: {error}",
                        folder.display()
                    ),
                );
            }
        }
    }
    Ok(done)
}

/// No mount checks on Windows: a missing drive is an error of its own there.
#[cfg(windows)]
pub(crate) fn within_backup_root<T>(_folder: &Path, _record: bool, job: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    job()
}

/// A path as text to compare: no `\\?\` prefix, backslashes only, lower case, no trailing slash.
#[cfg(windows)]
pub(crate) type Key = String;

/// On Linux the path itself, compared by components.
#[cfg(target_os = "linux")]
pub(crate) type Key = PathBuf;

#[cfg(windows)]
pub(crate) fn key(path: &Path) -> String {
    let text = path.to_string_lossy().replace('/', "\\");
    let text = if let Some(share) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{share}")
    } else {
        text.strip_prefix(r"\\?\").map_or(text.clone(), str::to_string)
    };
    text.trim_end_matches('\\').to_lowercase()
}

#[cfg(target_os = "linux")]
pub(crate) fn key(path: &Path) -> PathBuf {
    path.to_path_buf()
}

/// Whether `inner` is `outer` or inside it, by keys from `key`.
#[cfg(windows)]
pub(crate) fn key_within(inner: &str, outer: &str) -> bool {
    inner == outer || inner.strip_prefix(outer).is_some_and(|rest| rest.starts_with('\\'))
}

#[cfg(target_os = "linux")]
pub(crate) fn key_within(inner: &Path, outer: &Path) -> bool {
    inner.starts_with(outer)
}

/// Whether `inner` is `outer`, or inside it, on disk.
pub(crate) fn within(inner: &Path, outer: &Path) -> io::Result<bool> {
    Ok(key_within(&key(&resolve(inner)?), &key(&resolve(outer)?)))
}

/// Refuses a write to `dest` unless it lies in `root` as written, and it and every folder between
/// them that exists is physically in `root` too. A junction or link on the way, or `dest` itself
/// being a link, would otherwise carry the write somewhere else. Folders that don't exist yet are
/// made inside the deepest one checked, so they stay in.
#[cfg(windows)]
pub(crate) fn ensure_inside(dest: &Path, root: &Path) -> io::Result<()> {
    let (full, base) = (std::path::absolute(dest)?, std::path::absolute(root)?);
    let base_key = key(&base);
    if !key_within(&key(&full), &base_key) {
        return Err(io::Error::other(format!("{} is outside {}", dest.display(), root.display())));
    }
    let real_root = key(&resolve(&base)?);
    let mut at = full.as_path();
    loop {
        match fs::symlink_metadata(at) {
            Ok(_) if !key_within(&key(&resolve(at)?), &real_root) => {
                return Err(io::Error::other(format!(
                    "{} leads outside {}, through a junction or link",
                    at.display(),
                    root.display()
                )));
            }
            Ok(_) => {}
            Err(error) if missing(&error) => {}
            Err(error) => return Err(error),
        }
        if key(at) == base_key {
            return Ok(());
        }
        match at.parent() {
            Some(parent) => at = parent,
            None => return Ok(()),
        }
    }
}

/// Check the destination and every prefix under the written root for path redirections.
/// This compares names at lookup time. Destructive operations require descriptor containment.
#[cfg(target_os = "linux")]
pub(crate) fn ensure_inside(dest: &Path, root: &Path) -> io::Result<()> {
    let (full, base) = (absolute(dest)?, absolute(root)?);
    if !full.starts_with(&base) {
        return Err(io::Error::other(format!("{} is outside {}", dest.display(), root.display())));
    }
    let real_root = resolve(&base)?;
    for at in full.ancestors().take_while(|at| *at != base) {
        match fs::symlink_metadata(at) {
            Ok(_) if !resolve(at)?.starts_with(&real_root) => {
                return Err(io::Error::other(format!(
                    "{} leads outside {}, through a link",
                    at.display(),
                    root.display()
                )));
            }
            Ok(_) => {}
            Err(error) if missing(&error) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// A folder as text to tell installs apart, as `same_folder` compares written paths.
#[cfg(windows)]
pub(crate) fn tidy_path(path: &Path) -> String {
    path.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_lowercase()
}

/// A path that isn't UTF-8 is written as its bytes, which no absolute path's text can match.
#[cfg(target_os = "linux")]
pub(crate) fn tidy_path(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let bytes = path.as_os_str().as_bytes();
    let kept = match bytes.iter().rposition(|&byte| byte != b'/') {
        Some(end) => &bytes[..=end],
        None => &bytes[..bytes.len().min(1)],
    };
    String::from_utf8(kept.to_vec()).unwrap_or_else(|_| format!("{kept:?}"))
}

#[cfg(windows)]
fn validate(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Component, Prefix};

    if path.as_os_str().encode_wide().any(|unit| unit == 0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "host path contains a NUL character"));
    }
    for part in path.components() {
        match part {
            Component::ParentDir => {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "host path contains a parent component"));
            }
            Component::Prefix(prefix) if matches!(prefix.kind(), Prefix::DeviceNS(_) | Prefix::Verbatim(_)) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "host path uses a Win32 device namespace prefix",
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Whether a host path is refused before it is compared: a `..` component, NUL, or (on Windows)
/// a Win32 device namespace prefix.
#[cfg(windows)]
pub(crate) fn refused(path: &Path) -> bool {
    validate(path).is_err()
}

#[cfg(target_os = "linux")]
pub(crate) fn refused(path: &Path) -> bool {
    validate(path).is_err()
}

/// As `same_folder`, but a refused path may be any folder, for a check that keeps two profiles'
/// files apart and must fail closed.
pub(crate) fn maybe_same_folder(a: &Path, b: &Path) -> bool {
    refused(a) || refused(b) || same_folder(a, b)
}

/// The same folder however it is written: on Windows either slash, any case, with or without one
/// at the end.
#[cfg(windows)]
pub(crate) fn same_folder(a: &Path, b: &Path) -> bool {
    // Where both exist this also sees through "..", short names and links.
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => tidy_path(&a) == tidy_path(&b),
        // Otherwise "." and ".." are worked out from the text alone, without the disk.
        _ => {
            let full = |path: &Path| std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
            tidy_path(&full(a)) == tidy_path(&full(b))
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn same_folder(a: &Path, b: &Path) -> bool {
    match (resolve(a), resolve(b)) {
        (Ok(a), Ok(b)) => a == b,
        // As on Windows, where either can't be followed the written paths decide.
        _ => matches!((absolute(a), absolute(b)), (Ok(a), Ok(b)) if a == b),
    }
}

/// Whether `inner` is `outer` or inside it as written. It never reads the disk: callers pair it
/// with `within` to find a path that a link leads elsewhere.
#[cfg(windows)]
pub(crate) fn contains_folder(outer: &Path, inner: &Path) -> bool {
    if refused(outer) || refused(inner) {
        return false;
    }
    let tidy = |path: &Path| PathBuf::from(path.to_string_lossy().replace('/', "\\").to_lowercase());
    tidy(inner).starts_with(tidy(outer))
}

#[cfg(target_os = "linux")]
pub(crate) fn contains_folder(outer: &Path, inner: &Path) -> bool {
    validate(outer).is_ok() && validate(inner).is_ok() && inner.starts_with(outer)
}

/// `path` moved from inside `from` to the same place inside `to`, as written, or None when it
/// isn't inside `from`.
#[cfg(windows)]
pub(crate) fn moved_path(path: &str, from: &str, to: &str) -> Option<String> {
    if path.is_empty() || refused(Path::new(to)) || !contains_folder(Path::new(from), Path::new(path)) {
        return None;
    }
    let rest: PathBuf = Path::new(path).components().skip(Path::new(from).components().count()).collect();
    // The folder itself: joining nothing would add a trailing slash.
    if rest.as_os_str().is_empty() {
        return Some(to.to_string());
    }
    Some(Path::new(to).join(rest).to_string_lossy().into_owned())
}

#[cfg(target_os = "linux")]
pub(crate) fn moved_path(path: &str, from: &str, to: &str) -> Option<String> {
    if path.is_empty() || validate(Path::new(to)).is_err() || !contains_folder(Path::new(from), Path::new(path)) {
        return None;
    }
    let rest = Path::new(path).strip_prefix(from).ok()?;
    if rest.as_os_str().is_empty() {
        return Some(to.to_owned());
    }
    Some(Path::new(to).join(rest).to_string_lossy().into_owned())
}

/// The same folder as written: on Windows in any case, with or without a slash at the end. It never
/// reads the disk, so it's what's used under the settings lock; `folder_taken` adds the check on disk first.
#[cfg(windows)]
pub(crate) fn same_written(a: &str, b: &str) -> bool {
    if refused(Path::new(a)) || refused(Path::new(b)) {
        return false;
    }
    fn normalized(text: &str) -> impl Iterator<Item = char> + '_ {
        text.trim_end_matches(['\\', '/'])
            .chars()
            .map(|c| if c == '/' { '\\' } else { c.to_ascii_lowercase() })
    }
    normalized(a).eq(normalized(b))
}

#[cfg(target_os = "linux")]
pub(crate) fn same_written(a: &str, b: &str) -> bool {
    let (a, b) = (Path::new(a), Path::new(b));
    validate(a).is_ok() && validate(b).is_ok() && a == b
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let base = std::env::temp_dir();
            for attempt in 0..100 {
                let path = base.join(format!("ark-host-path-{}-{attempt}", std::process::id()));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => panic!("create {}: {error}", path.display()),
                }
            }
            panic!("could not reserve a host path test folder in {}", base.display());
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            if let Err(error) = fs::remove_dir_all(&self.0) {
                eprintln!("remove {}: {error}", self.0.display());
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_recorded_backup_root_must_be_there_for_moves_and_reachability() {
        let temp = TempDir::new();
        let base = resolve(&temp.0).unwrap();
        crate::linux::roots::TEST_UUIDS.set(true);
        TEST_ROOTS_FILE.with(|file| *file.borrow_mut() = Some(base.join("roots.json")));
        let disk = base.join("disk");
        let backups = disk.join("ServerA");
        let fresh = disk.join("new").join("deeper").join("ServerC");
        fs::create_dir_all(&disk).unwrap();
        assert!(
            !reachable(&fresh),
            "two missing levels with no recorded root can't be told apart from a missing mount"
        );

        within_backup_root(&backups, true, || fs::create_dir_all(&backups)).unwrap();
        assert!(backups.join(".arkhub-root-id").is_file());
        assert!(fs::read_to_string(base.join("roots.json")).unwrap().contains("ServerA"));
        assert!(reachable(&fresh), "a fresh profile's folder beside a checked root is reachable");
        assert!(reachable(&backups.join("new").join("deeper")));

        // The disk goes, leaving an empty folder at its name, as an unmounted mount point does.
        fs::rename(&disk, base.join("unplugged")).unwrap();
        fs::create_dir_all(&backups).unwrap();
        assert!(!reachable(&backups), "an empty mount point no longer passes");
        assert!(!reachable(&backups.join("new").join("deeper")));
        assert!(!reachable(&fresh));
        let from = base.join("from");
        fs::create_dir_all(&from).unwrap();
        let backup = from.join("TheIsland_WP_01.01.2026_00.00.00.zip");
        fs::write(&backup, b"zip").unwrap();
        let error = crate::backup::move_all(&from, &backups).unwrap_err();
        assert!(error.to_string().contains("root not available"), "{error}");
        assert!(backup.is_file());
        assert_eq!(fs::read_dir(&backups).unwrap().count(), 0, "nothing lands on the disk underneath");
        let ran = std::cell::Cell::new(false);
        let job = || {
            ran.set(true);
            Ok(())
        };
        assert!(within_backup_root(&backups, true, job).is_err());
        assert!(!ran.get());

        // Back in place, it checks out again and the move goes through.
        fs::remove_dir_all(&disk).unwrap();
        fs::rename(base.join("unplugged"), &disk).unwrap();
        assert!(reachable(&backups));
        assert_eq!(crate::backup::move_all(&from, &backups).unwrap(), 1);
        assert!(backups.join("TheIsland_WP_01.01.2026_00.00.00.zip").is_file());
        crate::linux::roots::TEST_UUIDS.set(false);
        TEST_ROOTS_FILE.with(|file| *file.borrow_mut() = None);
    }

    #[cfg(windows)]
    fn link(base: &Path, name: &str, target: &str) {
        let out = std::process::Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(name.replace('/', "\\"))
            .arg(target)
            .current_dir(base)
            .output()
            .unwrap();
        assert!(out.status.success(), "mklink {name}: {:?}", out);
    }

    #[cfg(target_os = "linux")]
    fn link(base: &Path, name: &str, target: &str) {
        std::os::unix::fs::symlink(base.join(target), base.join(name)).unwrap();
    }

    fn kind<T>(result: io::Result<T>) -> String {
        result.map_or_else(|error| format!("{:?}", error.kind()), |_| "ok".into())
    }

    #[test]
    fn host_path_cases() {
        let temp = TempDir::new();
        let base = &temp.0;
        for folder in ["ark/Saved", "ARK/Saved", "other", "media"] {
            fs::create_dir_all(base.join(folder)).unwrap();
        }
        link(base, "ark/away", "ARK");
        link(base, "ark/outside", "other");
        // A link into a volume that is no longer mounted.
        #[cfg(target_os = "linux")]
        link(base, "usb", "unplugged");

        let root = base.join("ark");
        let srv = base.join("srv");
        let ark = srv.join("ark");
        let backups = ark.join("Backups");
        let new = base.join("new");
        let moved = new.join("Backups");
        let windows = cfg!(windows);
        #[cfg(windows)]
        let (isdir, enomedium, enolink, missing_expected) = (21, 123, 67, true);
        #[cfg(target_os = "linux")]
        let (isdir, enomedium, enolink, missing_expected) = (21, 123, 67, false);
        #[cfg(target_os = "linux")]
        let bytes = |name: &'static [u8]| {
            use std::os::unix::ffi::OsStrExt;
            base.join(std::ffi::OsStr::from_bytes(name))
        };

        macro_rules! row {
            ($name:literal, $actual:expr, $expected:expr) => {
                ($name, format!("{:?}", $actual), format!("{:?}", $expected))
            };
        }

        let cases = [
            row!("hub-contains-nested", contains_folder(&ark, &ark.join("x")), true),
            row!("hub-contains-itself", contains_folder(&ark, &ark.join("")), true),
            row!("hub-contains-sibling", contains_folder(&ark, &srv.join("ark2")), false),
            row!("hub-contains-other-case", contains_folder(&ark, &srv.join("ARK")), windows),
            row!("hub-contains-dotdot", contains_folder(&ark, &ark.join("../other")), false),
            row!(
                "hub-moved-path",
                moved_path(backups.to_str().unwrap(), ark.to_str().unwrap(), new.to_str().unwrap()),
                moved.to_str()
            ),
            row!("hub-same-folder-other-case-missing", same_folder(&srv.join("Ark"), &ark), windows),
            row!("hub-same-folder-other-case-on-disk", same_folder(&root, &base.join("ARK")), windows),
            row!(
                "hub-same-folder-dotdot-missing",
                same_folder(&srv.join("new/../ark"), &ark),
                windows
            ),
            row!(
                "hub-backslash-name-is-not-a-folder",
                same_folder(&srv.join(r"a\b"), &srv.join("a/b")),
                windows
            ),
            row!("hub-same-written-other-case", same_written("/srv/Ark/", "/srv/ark"), windows),
            row!("hub-within-other-case", within(&base.join("ARK/Saved"), &root).unwrap(), windows),
            row!(
                "hub-resolve-missing-dotdot",
                kind(resolve(&root.join("new/../../other"))),
                if windows { "ok" } else { "InvalidInput" }
            ),
            row!("hub-inside-plain", kind(ensure_inside(&root.join("Saved/x"), &root)), "ok"),
            row!(
                "hub-inside-link-out",
                kind(ensure_inside(&root.join("away/x"), &root)),
                if windows { "ok" } else { "Other" }
            ),
            row!(
                "hub-inside-missing-dotdot",
                ensure_inside(&root.join("new/../../other/x"), &root).is_err(),
                true
            ),
            row!(
                "hub-reachable-unplugged-disk",
                reachable(&base.join("media/nobody/usb/Backups")),
                windows
            ),
            row!(
                "hub-missing-means-eisdir",
                missing(&io::Error::from_raw_os_error(isdir)),
                missing_expected
            ),
            row!(
                "hub-missing-means-enomedium",
                missing(&io::Error::from_raw_os_error(enomedium)),
                missing_expected
            ),
            row!(
                "hub-missing-means-enolink",
                missing(&io::Error::from_raw_os_error(enolink)),
                missing_expected
            ),
            // As written: a link on the way is for `within` to see.
            row!("host-contains-through-link", contains_folder(&root, &root.join("away/x")), true),
            row!(
                "host-moved-path-through-link",
                moved_path(root.join("away/x").to_str().unwrap(), root.to_str().unwrap(), new.to_str().unwrap()),
                new.join("away").join("x").to_str()
            ),
            row!(
                "host-same-folder-unreadable-itself",
                same_folder(&base.join("usb/x"), &base.join("usb/x")),
                true
            ),
            row!(
                "host-tidy-path",
                tidy_path(Path::new("/srv/Ark/")),
                if windows { r"\srv\ark" } else { "/srv/Ark" }
            ),
            row!("host-reachable-not-made-yet", reachable(&root.join("NotYet")), true),
            row!("host-maybe-same-refused", maybe_same_folder(&srv.join("new/../ark"), &ark), true),
            row!("host-maybe-same-distinct", maybe_same_folder(&srv.join("a"), &srv.join("b")), false),
            #[cfg(target_os = "linux")]
            row!(
                "host-tidy-path-non-utf8",
                tidy_path(&bytes(b"name-\xff")) == tidy_path(&bytes(b"name-\xfe")),
                false
            ),
            row!(
                "host-inside-distinct-link-out",
                kind(ensure_inside(&root.join("outside/x"), &root)),
                "Other"
            ),
            #[cfg(target_os = "linux")]
            row!(
                "host-same-folder-non-utf8",
                same_folder(&bytes(b"name-\xff"), &bytes(b"name-\xfe")),
                false
            ),
            #[cfg(target_os = "linux")]
            row!("host-resolve-nul", kind(resolve(&bytes(b"a\0b"))), "InvalidInput"),
            #[cfg(target_os = "linux")]
            row!("host-same-written-nul", same_written("a\0b", "a\0b"), false),
            #[cfg(target_os = "linux")]
            row!(
                "host-moved-path-dotdot-dest",
                moved_path("/srv/ark/x", "/srv/ark", "/new/.."),
                None::<String>
            ),
            #[cfg(target_os = "linux")]
            row!("host-reachable-dangling-link", reachable(&base.join("usb")), false),
        ];
        let mut failed = 0;
        for (name, actual, expected) in cases {
            if actual == expected {
                println!("PASS {name}");
            } else {
                println!("FAIL {name}: got {actual}, expected {expected}");
                failed += 1;
            }
        }
        assert_eq!(failed, 0, "failed path cases");
    }

    #[cfg(windows)]
    #[test]
    fn same_written_normalizes_slashes_on_windows() {
        assert!(same_written(r"C:\Games\Ark", "c:/Games/Ark/"));
        assert!(same_written(r"C:\Games\Ark\", "C:/games/ark"));
        assert!(!same_written(r"C:\Games\Ark", r"C:\Games\Ark2"));
    }

    #[test]
    fn host_refused_rejects_parent_nul_and_windows_device_prefixes() {
        #[cfg(windows)]
        {
            for bad in [
                r"C:\Servers\A\..\B",
                "C:\\Servers\\A\0B",
                r"\\.\PhysicalDrive0",
                r"\\.\C:\Servers",
                r"\\?\GLOBALROOT\Device\Harddisk0",
            ] {
                assert!(refused(Path::new(bad)), "should refuse {bad:?}");
                assert!(!contains_folder(Path::new(r"C:\Servers"), Path::new(bad)));
                assert!(!same_written(bad, bad));
            }
            assert!(moved_path(r"C:\Servers\A\x", r"C:\Servers\A", r"D:\New\..").is_none());
            for ok in [r"C:\Servers\A", r"\\?\C:\Servers\A", r"\\nas\share\Ark", r"\\?\UNC\nas\share\Ark"] {
                assert!(!refused(Path::new(ok)), "should allow {ok:?}");
            }
        }
        #[cfg(target_os = "linux")]
        {
            assert!(refused(Path::new("/srv/a/../b")));
            assert!(!contains_folder(Path::new("/srv/a"), Path::new("/srv/a/../b")));
            assert!(!refused(Path::new("/srv/a")));
        }
    }

    #[test]
    fn resolve_rejects_paths_traversing_a_regular_file() {
        let temp = TempDir::new();
        let file = temp.0.join("not-a-dir");
        fs::write(&file, b"plain").unwrap();
        assert!(resolve(&file).is_ok());
        let err = resolve(&file.join("child")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotADirectory, "{err}");
    }
}
