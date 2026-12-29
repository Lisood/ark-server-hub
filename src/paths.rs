//! Where a path really is on disk. Two settings can name one folder in different ways, through a
//! junction, a link, another case or slash, and a write can be carried out of a folder by a junction
//! inside it. These follow every redirection to the folder the files actually land in.
//!
//! Each reads the disk, so they're never called under the settings lock.

pub(crate) mod host;

pub(crate) use host::{ensure_inside, reachable, resolve, within};
use host::{key, key_within, Key};

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Lexical grouping for schedule previews. No file access or ownership checks.
#[cfg(feature = "desktop")]
pub(crate) fn install_label(folder: &str) -> String {
    let label = folder.trim_end_matches(['/', '\\']);
    if cfg!(windows) {
        label.replace('/', "\\").to_lowercase()
    } else {
        label.into()
    }
}

#[cfg(windows)]
pub(crate) const OPEN_REPARSE_POINT: u32 = 0x0020_0000;

#[cfg(windows)]
pub(crate) fn is_reparse(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    meta.file_attributes() & 0x400 != 0
}

/// A symbolic link is Linux's only redirection a path can hold.
#[cfg(not(windows))]
pub(crate) fn is_reparse(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

/// Windows' volume serial and 128-bit file ID. Unlike a resolved pathname, this distinguishes
/// the same directory after a rename from a new directory at either name.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[repr(C)]
pub(crate) struct FileId {
    volume: u64,
    id: [u8; 16],
}

/// Bound recovery scans per physical volume without holding engine locks or
/// delaying scheduled backups. Only offline tests and investigation workers
/// participate. Open the file first so aliases of a volume share the same slot.
pub(crate) struct ArchiveRead(u64);

static SCANNING: std::sync::Mutex<std::collections::BTreeSet<u64>> = std::sync::Mutex::new(std::collections::BTreeSet::new());
static AVAILABLE: std::sync::Condvar = std::sync::Condvar::new();

impl ArchiveRead {
    pub(crate) fn claim(file: &fs::File) -> io::Result<Self> {
        let volume = FileId::of(file)?.volume;
        // Parallel test fixtures share a CI disk, including slow encrypted scans.
        // Keep the short interactive timeout for actual recovery requests.
        let timeout = if cfg!(test) {
            std::time::Duration::from_secs(30)
        } else {
            std::time::Duration::from_millis(500)
        };
        let held = SCANNING.lock().unwrap_or_else(|error| error.into_inner());
        let (mut held, _) = AVAILABLE
            .wait_timeout_while(held, timeout, |busy| busy.contains(&volume))
            .unwrap_or_else(|error| error.into_inner());
        if !held.insert(volume) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "Another backup on this drive is being checked",
            ));
        }
        Ok(Self(volume))
    }
}

impl Drop for ArchiveRead {
    fn drop(&mut self) {
        SCANNING.lock().unwrap_or_else(|error| error.into_inner()).remove(&self.0);
        AVAILABLE.notify_all();
    }
}

#[cfg(windows)]
impl FileId {
    pub(crate) fn of(file: &fs::File) -> io::Result<Self> {
        const FILE_ID_INFO: i32 = 18;
        let mut id = Self { volume: 0, id: [0; 16] };
        // SAFETY: `id` has the FILE_ID_INFO layout and size.
        unsafe { file_info(file, FILE_ID_INFO, &mut id)? };
        if id.id == [0; 16] {
            return Err(io::Error::other("The file system did not provide a file ID"));
        }
        Ok(id)
    }

    pub(crate) fn directory(path: &Path) -> io::Result<Self> {
        use std::os::windows::fs::OpenOptionsExt;
        const BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const READ_ATTRIBUTES: u32 = 0x80;
        let file = fs::File::options()
            .access_mode(READ_ATTRIBUTES)
            .custom_flags(BACKUP_SEMANTICS | OPEN_REPARSE_POINT)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_dir() || is_reparse(&meta) {
            return Err(io::Error::other(format!("{} is not an ordinary directory", path.display())));
        }
        Self::of(&file)
    }
}

/// On Linux the device and inode number, the inode in the first eight bytes.
#[cfg(not(windows))]
impl FileId {
    pub(crate) fn of(file: &fs::File) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        Ok(Self {
            volume: meta.dev(),
            id: Self::inode(&meta),
        })
    }

    fn inode(meta: &fs::Metadata) -> [u8; 16] {
        let mut id = [0; 16];
        id[..8].copy_from_slice(&std::os::unix::fs::MetadataExt::ino(meta).to_le_bytes());
        id
    }

    /// The directory at `path` itself, never one a link there leads to: the opened folder must be the
    /// one `symlink_metadata` saw, so a link swapped in between is caught.
    pub(crate) fn directory(path: &Path) -> io::Result<Self> {
        let seen = fs::symlink_metadata(path)?;
        if !seen.is_dir() || is_reparse(&seen) {
            return Err(io::Error::other(format!("{} is not an ordinary directory", path.display())));
        }
        let id = Self::of(&fs::File::open(path)?)?;
        let seen_id = Self {
            volume: std::os::unix::fs::MetadataExt::dev(&seen),
            id: Self::inode(&seen),
        };
        if id != seen_id {
            return Err(io::Error::other(format!("{} changed while it was checked", path.display())));
        }
        Ok(id)
    }
}

#[cfg(windows)]
unsafe fn file_info<T>(file: &fs::File, class: i32, out: &mut T) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandleEx(handle: std::os::windows::io::RawHandle, class: i32, out: *mut std::ffi::c_void, size: u32) -> i32;
    }
    // SAFETY: the handle is live and the caller provides the matching layout for `class`.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            class,
            std::ptr::from_mut(out).cast(),
            std::mem::size_of::<T>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Whether `path` is a link: a symbolic one, or one of several names (hard links) for the same file.
#[cfg(windows)]
pub(crate) fn is_linked_file(path: &Path) -> io::Result<bool> {
    use std::os::windows::fs::OpenOptionsExt;
    if fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Ok(true);
    }
    #[repr(C)]
    struct StandardInfo {
        sizes: [i64; 2],
        links: u32,
        delete_pending: u8,
        directory: u8,
    }
    const FILE_STANDARD_INFO: i32 = 1;
    const READ_ATTRIBUTES: u32 = 0x80;
    let file = fs::File::options().access_mode(READ_ATTRIBUTES).open(path)?;
    let mut info = StandardInfo {
        sizes: [0; 2],
        links: 0,
        delete_pending: 0,
        directory: 0,
    };
    // SAFETY: `info` has the FILE_STANDARD_INFO layout and size.
    unsafe { file_info(&file, FILE_STANDARD_INFO, &mut info)? };
    Ok(info.links > 1)
}

#[cfg(not(windows))]
pub(crate) fn is_linked_file(path: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(path)?;
    Ok(meta.file_type().is_symlink() || meta.nlink() > 1)
}

#[cfg(windows)]
pub(crate) fn change_time(file: &fs::File) -> io::Result<i64> {
    #[repr(C)]
    struct BasicInfo {
        times: [i64; 4],
        attributes: u32,
    }
    const FILE_BASIC_INFO: i32 = 0;
    let mut info = BasicInfo {
        times: [0; 4],
        attributes: 0,
    };
    // SAFETY: `info` has the FILE_BASIC_INFO layout and size.
    unsafe { file_info(file, FILE_BASIC_INFO, &mut info)? };
    Ok(info.times[3])
}

/// The inode change time in nanoseconds, compared only with another reading of the same file.
#[cfg(not(windows))]
pub(crate) fn change_time(file: &fs::File) -> io::Result<i64> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    Ok(meta.ctime().saturating_mul(1_000_000_000).saturating_add(meta.ctime_nsec()))
}

/// Names that mean different things with and without the verbatim prefix must not be passed to a
/// transfer. In particular, turning `dir.` into a literal name can make the install unreachable.
pub(crate) fn valid_transfer_component(name: &str) -> bool {
    crate::config::single_folder(name)
        && !name.ends_with(['.', ' '])
        && !matches!(
            name.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase().as_str(),
            "CON"
                | "PRN"
                | "AUX"
                | "NUL"
                | "CONIN$"
                | "CONOUT$"
                | "COM1"
                | "COM2"
                | "COM3"
                | "COM4"
                | "COM5"
                | "COM6"
                | "COM7"
                | "COM8"
                | "COM9"
                | "COM¹"
                | "COM²"
                | "COM³"
                | "LPT1"
                | "LPT2"
                | "LPT3"
                | "LPT4"
                | "LPT5"
                | "LPT6"
                | "LPT7"
                | "LPT8"
                | "LPT9"
                | "LPT¹"
                | "LPT²"
                | "LPT³"
        )
}

pub(crate) fn check_transfer_name(path: &Path) -> io::Result<()> {
    use std::path::{Component, Prefix};
    let normal = |name: &std::ffi::OsStr| name.to_str().is_some_and(valid_transfer_component);
    if path.is_absolute()
        && path.file_name().is_some()
        && path.components().all(|part| match part {
            Component::Prefix(prefix) => matches!(
                prefix.kind(),
                Prefix::Disk(_) | Prefix::VerbatimDisk(_) | Prefix::UNC(..) | Prefix::VerbatimUNC(..)
            ),
            Component::RootDir => true,
            Component::Normal(name) => normal(name),
            _ => false,
        })
    {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Choose a full folder path with ordinary directory names, below a drive or share root",
        ))
    }
}

/// Resolve the parent without following anything already occupying the final name.
pub(crate) fn resolved_name(path: &Path) -> io::Result<PathBuf> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Choose a folder below a drive or share root",
        ));
    };
    Ok(fs::canonicalize(parent)?.join(name))
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    pub(crate) fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
}

/// Nul-terminated UTF-16 of a text. A nul inside isn't refused, unlike `wide_path`.
#[cfg(windows)]
pub(crate) fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// Does `act`, again for up to a second while Windows says another program holds the file: a virus scanner or indexer
/// reads what was just written.
pub(crate) fn while_held<T>(mut act: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    const SHARING_VIOLATION: i32 = 32;
    for _ in 0..10 {
        match act() {
            Err(error) if cfg!(windows) && error.raw_os_error() == Some(SHARING_VIOLATION) => {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            done => return done,
        }
    }
    act()
}

/// Nul-terminated UTF-16 of a path. One with a nul inside is an error.
#[cfg(windows)]
pub(crate) fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    let mut text: Vec<_> = path.as_os_str().encode_wide().collect();
    if text.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid file path"));
    }
    text.push(0);
    Ok(text)
}

/// Same-volume rename with no replacement, even when the destination was occupied since checking.
#[cfg(windows)]
pub(crate) fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    fn native(path: &Path) -> io::Result<Vec<u16>> {
        let absolute = std::path::absolute(path)?;
        let wide = wide_path(&absolute)?;
        if wide.len() <= 260 || wide.starts_with(&[92, 92, 63, 92]) || wide.starts_with(&[92, 92, 46, 92]) {
            return Ok(wide);
        }
        // Canonicalize only the existing parent to obtain a verbatim path for the new leaf.
        let parent = absolute.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let name = absolute.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        wide_path(&std::fs::canonicalize(parent)?.join(name))
    }
    let (from, to) = (native(from)?, native(to)?);
    const WRITE_THROUGH: u32 = 8;
    // SAFETY: both buffers are nul-terminated and live for the call.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), WRITE_THROUGH) } != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Same-volume rename with no replacement, even when the destination was occupied since checking.
#[cfg(target_os = "linux")]
pub(crate) fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::fd::AsFd;
    use std::os::unix::fs::OpenOptionsExt;

    fn open_parent<'a>(path: &'a Path, role: &str) -> io::Result<(fs::File, &'a std::ffi::OsStr)> {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{role} path has no parent directory"),
            ));
        };
        let dir = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
        let fd = fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY).open(dir)?;
        Ok((fd, name))
    }
    let (from_dir, from_name) = open_parent(from, "source")?;
    let (to_dir, to_name) = open_parent(to, "target")?;
    crate::linux::fs::rename_noreplace(from_dir.as_fd(), from_name, to_dir.as_fd(), to_name)
}

/// Refused on other targets without an atomic no-replace rename helper.
#[cfg(not(any(windows, target_os = "linux")))]
pub(crate) fn rename_new(_from: &Path, _to: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Moving a folder without replacing what is there isn't available on this system yet",
    ))
}

/// A recursive removal or move may own a real directory, never a junction by that name.
pub fn reject_reparse_root(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if is_reparse(&meta) => Err(io::Error::other(format!(
            "{} is a junction or other redirected folder",
            path.display()
        ))),
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// A path as it really is on disk, ready to compare with others.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Real(Key);

impl Real {
    pub fn of(path: &Path) -> io::Result<Self> {
        Ok(Self(key(&resolve(path)?)))
    }

    pub fn from_resolved(path: &Path) -> Self {
        Self(key(path))
    }

    /// Whether this is `outer` or inside it.
    pub fn within(&self, outer: &Real) -> bool {
        key_within(&self.0, &outer.0)
    }

    /// Whether the two share files: the same, or one inside the other.
    pub fn overlaps(&self, other: &Real) -> bool {
        self.within(other) || other.within(self)
    }
}

/// Where a server's save folder `saves` really is, when a junction or link on the way from its install `install`
/// leads it away. An install that is itself reached through one isn't.
pub fn led_elsewhere(saves: &Path, install: &Path) -> Option<PathBuf> {
    let real = resolve(saves).ok()?;
    let expected = match saves.strip_prefix(install) {
        Ok(inside) => resolve(install).ok()?.join(inside),
        Err(_) => std::path::absolute(saves).ok()?,
    };
    (Real::from_resolved(&real) != Real::from_resolved(&expected)).then_some(real)
}

/// Compares `other` with `mine` on disk by `relation`, given `other`'s real path and `mine`. When
/// `other` can't be resolved, as with a link to a folder that's gone or one that can't be read, it
/// may share files with `mine` only where the deepest folder of it that can be overlaps `mine`, and
/// that's Ok(true). Otherwise the error says why it couldn't be checked, for the caller to leave it
/// out and say so, as one broken setting mustn't make every folder look shared.
pub fn compare(other: &Path, mine: &Real, relation: impl Fn(&Real, &Real) -> bool) -> io::Result<bool> {
    match Real::of(other) {
        Ok(real) => Ok(relation(&real, mine)),
        Err(error) => {
            let nearest = other.ancestors().skip(1).find_map(|folder| Real::of(folder).ok());
            if nearest.is_some_and(|folder| folder.overlaps(mine)) {
                Ok(true)
            } else {
                Err(error)
            }
        }
    }
}

/// Refuses any symbolic link or Windows reparse point at any component strictly below `root`
/// along `dest`, stopping once a component does not exist yet.
pub(crate) fn reject_reparse_beneath(dest: &Path, root: &Path) -> io::Result<()> {
    let (full, base) = (std::path::absolute(dest)?, std::path::absolute(root)?);
    if !key_within(&key(&full), &key(&base)) {
        return Err(io::Error::other(format!("{} is outside {}", dest.display(), root.display())));
    }
    let skip = base.components().count();
    let mut cursor = base;
    for part in full.components().skip(skip) {
        cursor.push(part);
        match fs::symlink_metadata(&cursor) {
            Ok(meta) if is_reparse(&meta) => {
                return Err(io::Error::other(format!(
                    "{} leads through a junction or symbolic link inside {}, so it was refused",
                    dest.display(),
                    root.display()
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(error),
            Ok(_) => {}
        }
    }
    Ok(())
}

/// As `ensure_inside`, refusing any junction or link on the way that carries `dest` out of `root`
/// or through a symlink/reparse point beneath `root`. When `dest` lands inside one of `others`,
/// the error names that server's folder; any other escape out of `root` is also refused.
pub fn ensure_lands_clear(dest: &Path, root: &Path, others: &[PathBuf]) -> io::Result<()> {
    let (full, base) = (std::path::absolute(dest)?, std::path::absolute(root)?);
    if !key_within(&key(&full), &key(&base)) {
        return Err(io::Error::other(format!("{} is outside {}", dest.display(), root.display())));
    }
    if ensure_inside(dest, root).is_ok() {
        return reject_reparse_beneath(dest, root);
    }
    let (real_root, landing) = (Real::of(&base)?, Real::of(&full)?);
    for other in others.iter().filter(|other| !other.as_os_str().is_empty()) {
        // Even a folder that holds `root`, as an install shared by two profiles holds their Saved
        // folder, is refused outside `root` itself, or a junction could reach the rest of that install.
        if compare(other, &landing, |other, landing| landing.within(other))? {
            return Err(io::Error::other(format!(
                "{} leads through a junction or link into {}, which another server uses, so it was refused",
                dest.display(),
                other.display()
            )));
        }
    }
    if !landing.within(&real_root) {
        return Err(io::Error::other(format!(
            "{} leads outside {} through a junction or link, so it was refused",
            dest.display(),
            root.display()
        )));
    }
    reject_reparse_beneath(dest, root)
}

/// Result of validating and opening a directory for read-only investigation scanning.
/// Never follows symbolic links or Windows junctions at `dir`, `base`, or any component between them.
pub(crate) enum ScanDir {
    /// Directory is reachable, real (not a link/junction), and opened for listing.
    Readable(Box<fs::ReadDir>),
    /// Normal absent leaf (or uncreated subpath under a verified, readable `base`).
    Absent,
    /// Folder or its base is offline, unmounted, or unreachable.
    Unreachable,
    /// Symbolic link or Windows junction (live or dangling) encountered at `dir`, `base`, or in between.
    Symlink,
    /// Missing base/ancestor, non-directory ancestor/leaf, broken resolution, or I/O error.
    Unreadable(io::Error),
}

fn clean_scan_path(path: &Path, label: &str) -> Result<PathBuf, ScanDir> {
    use std::path::Component;

    if path.as_os_str().is_empty() {
        return Err(ScanDir::Unreadable(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{label} path is empty"),
        )));
    }
    if host::refused(path) {
        return Err(ScanDir::Unreadable(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{label} path contains an invalid or parent traversal component"),
        )));
    }
    let full = std::path::absolute(path).map_err(ScanDir::Unreadable)?;
    if full.components().any(|part| matches!(part, Component::ParentDir)) {
        return Err(ScanDir::Unreadable(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{label} path contains a parent traversal component"),
        )));
    }
    Ok(full.components().filter(|part| !matches!(part, Component::CurDir)).collect())
}

fn check_existing_dir(path: &Path, missing_detail: &str) -> Result<PathBuf, ScanDir> {
    match fs::symlink_metadata(path) {
        Ok(meta) if is_reparse(&meta) => Err(ScanDir::Symlink),
        Ok(meta) if !meta.is_dir() => Err(ScanDir::Unreadable(io::Error::new(
            io::ErrorKind::NotADirectory,
            "Expected a folder, found another type of file",
        ))),
        Ok(_) => {
            if !reachable(path) {
                return Err(ScanDir::Unreachable);
            }
            resolve(path).map_err(ScanDir::Unreadable)
        }
        Err(err) if host::missing(&err) => {
            if !reachable(path) {
                return Err(ScanDir::Unreachable);
            }
            Err(ScanDir::Unreadable(
                resolve(path)
                    .err()
                    .unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, missing_detail)),
            ))
        }
        Err(err) => Err(ScanDir::Unreadable(err)),
    }
}

/// Validates and opens `dir` for read-only scanning without following symbolic links or junctions.
///
/// When `base` is given, `dir` must lie within `base` both lexically and after resolution, `base`
/// must exist as a reachable, real directory, and every existing component beneath `base` down to
/// `dir` must be a real, non-reparse directory; uncreated components beneath that verified `base`
/// return `ScanDir::Absent` once their deepest existing parent is confirmed readable and the
/// resolved leaf matches its expected position under the resolved `base`. When `base` is `None`,
/// `dir` may be `ScanDir::Absent` only when its immediate parent exists and is a reachable, real,
/// readable directory whose resolved path matches the leaf's resolved parent.
pub(crate) fn open_scan_dir(dir: &Path, base: Option<&Path>) -> ScanDir {
    let clean_dir = match clean_scan_path(dir, "Folder") {
        Ok(path) => path,
        Err(outcome) => return outcome,
    };

    if let Some(base) = base {
        let clean_base = match clean_scan_path(base, "Base folder") {
            Ok(path) => path,
            Err(outcome) => return outcome,
        };
        let dir_parts: Vec<_> = clean_dir.components().collect();
        let base_parts: Vec<_> = clean_base.components().collect();
        if !key_within(&key(&clean_dir), &key(&clean_base)) || dir_parts.len() < base_parts.len() {
            return ScanDir::Unreadable(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Folder path is outside its base folder",
            ));
        }
        let real_base = match check_existing_dir(&clean_base, "Base folder is missing or inaccessible") {
            Ok(real) => real,
            Err(outcome) => return outcome,
        };
        let suffix = &dir_parts[base_parts.len()..];
        let expected_real_dir = suffix.iter().fold(real_base.clone(), |mut path, &part| {
            path.push(part);
            path
        });
        let real_base_id = Real::from_resolved(&real_base);
        let expected_id = Real::from_resolved(&expected_real_dir);

        let mut cursor = clean_base.clone();
        for &part in suffix {
            let parent = cursor.clone();
            cursor.push(part);
            match fs::symlink_metadata(&cursor) {
                Ok(meta) if is_reparse(&meta) => return ScanDir::Symlink,
                Ok(meta) if !meta.is_dir() => {
                    return ScanDir::Unreadable(io::Error::new(
                        io::ErrorKind::NotADirectory,
                        "Expected a folder, found another type of file",
                    ));
                }
                Ok(_) => {
                    if !reachable(&cursor) {
                        return ScanDir::Unreachable;
                    }
                }
                Err(err) if host::missing(&err) => {
                    if !reachable(&cursor) {
                        return ScanDir::Unreachable;
                    }
                    if let Err(read_err) = fs::read_dir(&parent) {
                        return ScanDir::Unreadable(read_err);
                    }
                    return match resolve(&clean_dir) {
                        Ok(real_dir) => {
                            let real_dir_id = Real::from_resolved(&real_dir);
                            if real_dir_id.within(&real_base_id) && real_dir_id == expected_id {
                                ScanDir::Absent
                            } else {
                                ScanDir::Symlink
                            }
                        }
                        Err(resolve_err) => ScanDir::Unreadable(resolve_err),
                    };
                }
                Err(err) => return ScanDir::Unreadable(err),
            }
        }
        if !reachable(&clean_dir) {
            return ScanDir::Unreachable;
        }
        let real_dir = match resolve(&clean_dir) {
            Ok(real) => real,
            Err(err) => return ScanDir::Unreadable(err),
        };
        let real_dir_id = Real::from_resolved(&real_dir);
        if !real_dir_id.within(&real_base_id) || real_dir_id != expected_id {
            return ScanDir::Symlink;
        }
        return match fs::read_dir(&clean_dir) {
            Ok(entries) => ScanDir::Readable(Box::new(entries)),
            Err(err) => ScanDir::Unreadable(err),
        };
    }

    match fs::symlink_metadata(&clean_dir) {
        Ok(meta) if is_reparse(&meta) => ScanDir::Symlink,
        Ok(meta) if !meta.is_dir() => ScanDir::Unreadable(io::Error::new(
            io::ErrorKind::NotADirectory,
            "Expected a folder, found another type of file",
        )),
        Ok(_) => {
            if !reachable(&clean_dir) {
                return ScanDir::Unreachable;
            }
            if let Err(err) = resolve(&clean_dir) {
                return ScanDir::Unreadable(err);
            }
            match fs::read_dir(&clean_dir) {
                Ok(entries) => ScanDir::Readable(Box::new(entries)),
                Err(err) => ScanDir::Unreadable(err),
            }
        }
        Err(err) if host::missing(&err) => {
            let Some(parent) = clean_dir.parent() else {
                return if !reachable(&clean_dir) {
                    ScanDir::Unreachable
                } else {
                    ScanDir::Unreadable(err)
                };
            };
            let real_parent = match check_existing_dir(parent, "Parent folder is missing or inaccessible") {
                Ok(real) => real,
                Err(outcome) => return outcome,
            };
            if !reachable(&clean_dir) {
                return ScanDir::Unreachable;
            }
            let real_dir = match resolve(&clean_dir) {
                Ok(real) => real,
                Err(resolve_err) => return ScanDir::Unreadable(resolve_err),
            };
            let Some(name) = clean_dir.file_name() else {
                return ScanDir::Unreadable(err);
            };
            let real_parent_id = Real::from_resolved(&real_parent);
            let real_dir_id = Real::from_resolved(&real_dir);
            let expected_id = Real::from_resolved(&real_parent.join(name));
            if !real_dir_id.within(&real_parent_id) || real_dir_id != expected_id {
                return ScanDir::Symlink;
            }
            match fs::read_dir(parent) {
                Ok(_) => ScanDir::Absent,
                Err(read_err) => ScanDir::Unreadable(read_err),
            }
        }
        Err(err) => ScanDir::Unreadable(err),
    }
}

/// A unique temporary path, left absent until the test needs to create it.
#[cfg(test)]
pub(crate) struct TestDir(PathBuf);

#[cfg(test)]
impl TestDir {
    pub(crate) fn new(name: &str) -> Self {
        let id = crate::config::new_id();
        Self(std::env::temp_dir().join(format!("{name}-{id}")))
    }
}

#[cfg(test)]
impl std::ops::Deref for TestDir {
    type Target = PathBuf;

    fn deref(&self) -> &PathBuf {
        &self.0
    }
}

#[cfg(test)]
impl AsRef<Path> for TestDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

#[cfg(test)]
impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A folder under the temp folder that is removed when this is dropped, even if the test fails on the way.
#[cfg(test)]
pub(crate) struct OwnDir(pub PathBuf);

#[cfg(test)]
impl std::ops::Deref for OwnDir {
    type Target = std::path::Path;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[cfg(test)]
impl Drop for OwnDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A new empty folder no other test shares (the name carries a count, not only the process).
#[cfg(test)]
pub(crate) fn own_dir(name: &str) -> OwnDir {
    OwnDir(scratch(name))
}

#[cfg(test)]
pub(crate) fn scratch(name: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("hub-{name}-{}-{next}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Makes `link` a junction to `target` for a test, or says it couldn't, so the test can be skipped.
#[cfg(test)]
pub(crate) fn junction(link: &Path, target: &Path) -> bool {
    let made = std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output();
    made.is_ok_and(|out| out.status.success()) && link.exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn same(a: &Path, b: &Path) -> io::Result<bool> {
        Ok(Real::of(a)? == Real::of(b)?)
    }

    fn overlap(a: &Path, b: &Path) -> io::Result<bool> {
        Ok(Real::of(a)?.overlaps(&Real::of(b)?))
    }

    fn folder(name: &str) -> PathBuf {
        scratch(&format!("paths-{name}"))
    }

    #[cfg(windows)]
    #[test]
    fn keys_ignore_case_slashes_and_the_long_path_prefix() {
        assert_eq!(key(Path::new(r"\\?\C:\Games\Ark\")), key(Path::new("c:/games/ark")));
        assert_eq!(key(Path::new(r"\\?\UNC\nas\share\Ark")), key(Path::new(r"\\NAS\Share\ark")));
        assert!(key_within(r"c:\games\ark", r"c:\games"));
        assert!(key_within(r"c:\games", r"c:\games"));
        assert!(!key_within(r"c:\games2", r"c:\games"), "a longer name isn't inside");
        assert!(key_within(r"c:\games", "c:"), "a drive's root holds everything on it");
    }

    #[cfg(windows)]
    #[test]
    fn transfer_names_cannot_be_reinterpreted_by_verbatim_windows_paths() {
        for bad in [
            r"C:\Games\Server.",
            r"C:\Games \Server",
            r"C:\Games\..\Server",
            r"C:\Games\NUL.txt",
            r"C:\Games\Server:stream",
        ] {
            assert!(check_transfer_name(Path::new(bad)).is_err(), "{bad}");
        }
        assert!(check_transfer_name(Path::new(r"C:\Games\Server 2")).is_ok());
        assert!(check_transfer_name(Path::new(r"\\?\C:\Games\Server 2")).is_ok());
    }

    #[test]
    fn a_path_that_does_not_exist_yet_resolves_through_the_part_that_does() {
        let dir = folder("tail");
        let real = resolve(&dir).unwrap();
        let wanted = dir.join("not").join("there").join("yet.txt");
        assert_eq!(
            key(&resolve(&wanted).unwrap()),
            key(&real.join("not").join("there").join("yet.txt"))
        );
        assert!(within(&wanted, &dir).unwrap());
        assert_eq!(
            same(&dir.join("A"), &dir.join("a")).unwrap(),
            cfg!(windows),
            "case makes another folder only on Linux"
        );
        assert!(!overlap(&dir.join("a"), &dir.join("b")).unwrap());
        assert!(overlap(&dir.join("a"), &dir.join("a").join("b")).unwrap());
        assert!(overlap(&dir.join("a").join("b"), &dir.join("a")).unwrap());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_junction_is_the_folder_it_leads_to() {
        let dir = folder("junction");
        let target = dir.join("target");
        fs::create_dir_all(&target).unwrap();
        if !junction(&dir.join("link"), &target) {
            eprintln!("skipped: couldn't make a junction");
            return;
        }
        assert!(same(&dir.join("link"), &target).unwrap());
        assert!(
            same(&dir.join("LINK").join("new"), &target.join("new")).unwrap(),
            "a tail that isn't there yet"
        );
        assert!(overlap(&dir.join("link").join("sub"), &target).unwrap());
        assert!(!within(&dir.join("link"), &dir.join("other")).unwrap());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_write_through_a_junction_out_of_its_folder_is_refused() {
        let dir = folder("inside");
        let (root, outside) = (dir.join("root"), dir.join("outside"));
        fs::create_dir_all(root.join("plain")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        ensure_inside(&root.join("plain").join("file.txt"), &root).unwrap();
        ensure_inside(&root.join("new").join("deeper").join("file.txt"), &root).unwrap();
        assert!(ensure_inside(&dir.join("file.txt"), &root).is_err(), "outside as written");
        assert!(ensure_inside(&root.join("..").join("file.txt"), &root).is_err(), "climbs out");
        if !junction(&root.join("away"), &outside) {
            eprintln!("skipped: couldn't make a junction");
            return;
        }
        assert!(ensure_inside(&root.join("away").join("file.txt"), &root).is_err());
        assert!(ensure_inside(&root.join("away").join("new").join("file.txt"), &root).is_err());
        // A root that is itself a junction is fine: its target is where everything goes.
        assert!(junction(&dir.join("root-link"), &root));
        ensure_inside(&dir.join("root-link").join("plain").join("file.txt"), &dir.join("root-link")).unwrap();
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_junction_to_a_missing_folder_is_an_error_not_a_new_name() {
        let dir = folder("dangling");
        let target = dir.join("target");
        fs::create_dir_all(&target).unwrap();
        if !junction(&dir.join("link"), &target) {
            eprintln!("skipped: couldn't make a junction");
            return;
        }
        fs::remove_dir(&target).unwrap();
        assert!(resolve(&dir.join("link").join("file.txt")).is_err());
        assert!(ensure_inside(&dir.join("link").join("file.txt"), &dir).is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn ensure_lands_clear_refuses_escape_outside_root_even_when_not_in_others() {
        let dir = folder("lands-clear");
        let (root, outside, other) = (dir.join("root"), dir.join("outside"), dir.join("other"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&other).unwrap();
        #[cfg(windows)]
        let linked = junction(&root.join("escape"), &outside);
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, root.join("escape")).is_ok();
        if !linked {
            eprintln!("skipped: couldn't create link");
            let _ = fs::remove_dir_all(dir);
            return;
        }
        let err = ensure_lands_clear(&root.join("escape").join("secret.json"), &root, std::slice::from_ref(&other))
            .unwrap_err()
            .to_string();
        assert!(err.contains("leads outside"), "{err}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn open_scan_dir_preserves_absent_leaves_and_rejects_missing_or_file_ancestors() {
        let dir = own_dir("paths-open-scan-dir");
        let base = dir.join("base");
        fs::create_dir_all(base.join("sub")).unwrap();

        // Normal existing dir and absent normal leaf both behave as expected.
        assert!(matches!(open_scan_dir(&base.join("sub"), Some(&base)), ScanDir::Readable(_)));
        assert!(matches!(
            open_scan_dir(&base.join("sub").join("leaf"), Some(&base)),
            ScanDir::Absent
        ));
        assert!(matches!(
            open_scan_dir(&base.join("uncreated").join("leaf"), Some(&base)),
            ScanDir::Absent
        ));
        assert!(matches!(open_scan_dir(&base.join("sub").join("leaf"), None), ScanDir::Absent));

        // Missing base or missing immediate parent (when no base is given) is Unreadable, never Absent.
        let missing_base = dir.join("missing-base");
        assert!(matches!(
            open_scan_dir(&missing_base.join("sub").join("leaf"), Some(&missing_base)),
            ScanDir::Unreadable(_)
        ));
        assert!(matches!(
            open_scan_dir(&missing_base.join("sub").join("leaf"), None),
            ScanDir::Unreadable(_) | ScanDir::Unreachable
        ));

        // A regular file at the leaf or at an intermediate ancestor is Unreadable, never Absent.
        let file = base.join("blocker-file");
        fs::write(&file, b"not-a-dir").unwrap();
        assert!(matches!(open_scan_dir(&file, Some(&base)), ScanDir::Unreadable(_)));
        assert!(matches!(open_scan_dir(&file.join("leaf"), Some(&base)), ScanDir::Unreadable(_)));
        assert!(matches!(
            open_scan_dir(&file.join("leaf"), None),
            ScanDir::Unreadable(_) | ScanDir::Unreachable
        ));

        // Dangling and live symlinks on Unix are rejected without following.
        #[cfg(unix)]
        {
            let target = dir.join("link-target");
            fs::create_dir_all(target.join("leaf")).unwrap();
            let link = base.join("sym");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(matches!(open_scan_dir(&link.join("leaf"), Some(&base)), ScanDir::Symlink));
            fs::remove_dir_all(&target).unwrap();
            assert!(matches!(open_scan_dir(&link.join("leaf"), Some(&base)), ScanDir::Symlink));
            assert!(matches!(open_scan_dir(&link, Some(&base)), ScanDir::Symlink));
        }
    }

    #[cfg(windows)]
    #[test]
    fn open_scan_dir_rejects_live_and_dangling_windows_junctions_beneath_base() {
        let dir = own_dir("paths-open-scan-dir-junction");
        let base = dir.join("base");
        let target = dir.join("target");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(target.join("leaf")).unwrap();
        let link = base.join("redirect");
        if !junction(&link, &target) {
            eprintln!("skipped: couldn't make a junction");
            return;
        }
        // Live junction at an intermediate ancestor or leaf is refused without following.
        assert!(matches!(open_scan_dir(&link.join("leaf"), Some(&base)), ScanDir::Symlink));
        assert!(matches!(open_scan_dir(&link.join("absent"), Some(&base)), ScanDir::Symlink));
        assert!(matches!(open_scan_dir(&link, Some(&base)), ScanDir::Symlink));

        // Dangling junction after its target is deleted is still refused, never treated as Absent.
        fs::remove_dir_all(&target).unwrap();
        assert!(matches!(open_scan_dir(&link.join("leaf"), Some(&base)), ScanDir::Symlink));
        assert!(matches!(open_scan_dir(&link, Some(&base)), ScanDir::Symlink));

        // Removing the junction and creating a real folder restores normal absent-leaf behavior.
        fs::remove_dir(&link).unwrap();
        fs::create_dir(&link).unwrap();
        assert!(matches!(open_scan_dir(&link.join("leaf"), Some(&base)), ScanDir::Absent));
    }

    #[test]
    fn open_scan_dir_rejects_dir_outside_base_and_enforces_root_and_linked_ancestor_boundaries() {
        let dir = own_dir("paths-open-scan-dir-boundaries");
        let base = dir.join("base");
        let outside = dir.join("outside");
        let prefix_sibling = dir.join("base2");
        fs::create_dir_all(base.join("sub")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&prefix_sibling).unwrap();

        // Paths outside `base` (sibling, prefix-colliding sibling, parent, traversal, or empty base) must be rejected.
        for (target, given_base) in [
            (outside.clone(), base.as_path()),
            (prefix_sibling.clone(), base.as_path()),
            (dir.to_path_buf(), base.as_path()),
            (base.join("..").join("outside"), base.as_path()),
            (base.join("sub"), Path::new("")),
        ] {
            assert!(
                matches!(open_scan_dir(&target, Some(given_base)), ScanDir::Unreadable(err) if err.kind() == io::ErrorKind::InvalidInput),
                "expected InvalidInput for dir={} base={}",
                target.display(),
                given_base.display()
            );
        }

        // A real `base` reached through a linked ancestor above `base` resolves as a trust root,
        // while a link at `base` itself or strictly below `base` is still rejected as `Symlink`.
        let real_mount = dir.join("real-mount");
        fs::create_dir_all(real_mount.join("server").join("sub")).unwrap();
        let linked_mount = dir.join("linked-mount");
        let linked_base = dir.join("linked-base");
        #[cfg(windows)]
        let linked = junction(&linked_mount, &real_mount) && junction(&linked_base, &base);
        #[cfg(unix)]
        let linked =
            std::os::unix::fs::symlink(&real_mount, &linked_mount).is_ok() && std::os::unix::fs::symlink(&base, &linked_base).is_ok();
        if !linked {
            eprintln!("skipped: couldn't create link");
            return;
        }

        let mounted_base = linked_mount.join("server");
        assert!(matches!(
            open_scan_dir(&mounted_base.join("sub"), Some(&mounted_base)),
            ScanDir::Readable(_)
        ));
        assert!(matches!(
            open_scan_dir(&mounted_base.join("sub").join("absent"), Some(&mounted_base)),
            ScanDir::Absent
        ));

        // Link below the mounted trust root is still refused.
        let nested_link = mounted_base.join("sub").join("escape");
        #[cfg(windows)]
        assert!(junction(&nested_link, &outside));
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &nested_link).unwrap();
        assert!(matches!(open_scan_dir(&nested_link, Some(&mounted_base)), ScanDir::Symlink));
        assert!(matches!(
            open_scan_dir(&nested_link.join("leaf"), Some(&mounted_base)),
            ScanDir::Symlink
        ));

        // Link at `base` itself (live or dangling) stays refused so linked backup/scan roots cannot alias.
        assert!(matches!(open_scan_dir(&linked_base, Some(&linked_base)), ScanDir::Symlink));
        assert!(matches!(
            open_scan_dir(&linked_base.join("sub"), Some(&linked_base)),
            ScanDir::Symlink
        ));
        assert!(matches!(
            open_scan_dir(&linked_base.join("sub").join("absent"), Some(&linked_base)),
            ScanDir::Symlink
        ));

        let doomed = dir.join("doomed-target");
        fs::create_dir_all(&doomed).unwrap();
        let dangling_root = dir.join("dangling-root");
        #[cfg(windows)]
        assert!(junction(&dangling_root, &doomed));
        #[cfg(unix)]
        std::os::unix::fs::symlink(&doomed, &dangling_root).unwrap();
        fs::remove_dir_all(&doomed).unwrap();
        assert!(matches!(
            open_scan_dir(&dangling_root.join("leaf"), Some(&dangling_root)),
            ScanDir::Symlink
        ));
        assert!(matches!(open_scan_dir(&dangling_root.join("leaf"), None), ScanDir::Symlink));
    }
}
