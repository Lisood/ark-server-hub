//! Descriptor-relative path resolution, identity, and publication.

use std::ffi::{CStr, CString, OsStr};
use std::fs::{File, Permissions};
use std::io::{self, Read, Write};
use std::mem::{size_of, MaybeUninit};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use ring::rand::{SecureRandom, SystemRandom};

use super::lease::{current_lease, in_use, with_lease, with_write_lease_at, LeaseKind};

fn relative_path(path: &OsStr) -> io::Result<CString> {
    let bytes = path.as_bytes();
    if bytes.is_empty()
        || bytes.starts_with(b"/")
        || bytes.split(|&byte| byte == b'/').any(|part| part == b"..")
        || path.to_str().is_none_or(|path| path.contains(['\\', ':']))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid relative path {path:?}"),
        ));
    }
    CString::new(bytes).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, format!("NUL in path {path:?}")))
}

pub(super) fn leaf_name(name: &OsStr) -> io::Result<CString> {
    if name.as_bytes().contains(&b'/') || name == "." {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("expected a single filename, got {name:?}"),
        ));
    }
    relative_path(name)
}

pub(super) fn os_error(operation: &str, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{operation}: {error}"))
}

/// The filesystems refused for game data, by `statfs` magic. Overlay's `/proc/<pid>/maps` names the
/// layer's file, not the one the Hub opens, so a running game goes unseen, and it has no file handles.
/// Only ext4, xfs and btrfs are qualified (LINUX_RELEASE_PLAN.md "Publication and identity").
fn refused_filesystem(magic: u64) -> Option<&'static str> {
    match magic & 0xffff_ffff {
        0xef53 | 0x5846_5342 | 0x9123_683e => None,
        0x794c_7630 => Some("overlayfs"),
        0x6969 => Some("NFS"),
        0xff53_4d42 | 0xfe53_4d42 | 0x517b => Some("CIFS/SMB"),
        0x4d44 => Some("FAT"),
        0x2011_bab0 => Some("exFAT"),
        0x6573_5546 => Some("FUSE"),
        _ => Some("a filesystem the Hub has not qualified"),
    }
}

/// Refuses a folder for installs, saves or cluster data on a filesystem the Hub can't qualify.
pub fn game_data_filesystem(path: &Path) -> io::Result<()> {
    let name = CString::new(path.as_os_str().as_bytes())?;
    let mut stat = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: name is NUL-terminated and stat is writable storage for one statfs.
    check(unsafe { libc::statfs(name.as_ptr(), stat.as_mut_ptr()) }, "statfs")?;
    // SAFETY: statfs succeeded, so it filled the struct.
    let magic = unsafe { stat.assume_init() }.f_type as u64;
    match refused_filesystem(magic) {
        Some(kind) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "{} is on {kind}, which can't hold game data. Use ext4, xfs or btrfs",
                path.display()
            ),
        )),
        None => Ok(()),
    }
}

pub(super) fn check(result: libc::c_int, operation: &str) -> io::Result<()> {
    if result == -1 {
        return Err(os_error(operation, io::Error::last_os_error()));
    }
    Ok(())
}

fn open_beneath(dir: BorrowedFd<'_>, path: &CStr, flags: libc::c_int, resolve: u64) -> io::Result<OwnedFd> {
    // SAFETY: open_how contains only integer fields and must be zero-filled for the syscall ABI.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = u64::from((flags | libc::O_CLOEXEC) as libc::c_uint);
    how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS | resolve;
    let mut retries = 0u32;
    let fd = loop {
        // SAFETY: path and how remain valid and dir is held throughout the call.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                dir.as_raw_fd(),
                path.as_ptr(),
                &raw const how,
                size_of::<libc::open_how>(),
            )
        };
        if fd != -1 {
            break fd;
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            // openat2(2) returns EAGAIN when a concurrent rename or mount change races with RESOLVE_BENEATH.
            Some(libc::EAGAIN) if retries < 16 => {
                retries += 1;
                continue;
            }
            Some(libc::EXDEV) => {
                return Err(io::Error::new(
                    io::ErrorKind::CrossesDevices,
                    format!("path {path:?} crosses a mount or directory boundary"),
                ))
            }
            Some(libc::ENOSYS | libc::EPERM | libc::EOPNOTSUPP | libc::EINVAL | libc::E2BIG) => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!("openat2 containment unsupported or denied: {error}"),
                ))
            }
            _ => return Err(os_error("openat2", error)),
        }
    };
    // SAFETY: the syscall returned a new, owned file descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) };
    // The device comparison also catches btrfs subvolumes.
    if resolve & libc::RESOLVE_NO_XDEV != 0 && !identity(dir)?.same_mount(identity(fd.as_fd())?) {
        return Err(io::Error::new(
            io::ErrorKind::CrossesDevices,
            format!("path {path:?} crosses a filesystem boundary"),
        ));
    }
    Ok(fd)
}

/// Open a directory below a held descriptor without following symlinks or crossing mounts.
pub fn open_dir(dir: BorrowedFd<'_>, path: &Path) -> io::Result<OwnedFd> {
    let path = relative_path(path.as_os_str())?;
    open_beneath(dir, &path, libc::O_RDONLY | libc::O_DIRECTORY, libc::RESOLVE_NO_XDEV)
}

/// Reach a configured root from its namespace anchor before checking the root's identity.
pub(super) fn open_configured_root(anchor: BorrowedFd<'_>, path: &Path) -> io::Result<OwnedFd> {
    let path = relative_path(path.as_os_str())?;
    open_beneath(anchor, &path, libc::O_RDONLY | libc::O_DIRECTORY, 0)
}

/// Open a regular file read-only without following symlinks or crossing mounts.
pub fn open_regular(dir: BorrowedFd<'_>, path: &Path) -> io::Result<File> {
    let path = relative_path(path.as_os_str())?;
    let fd = open_beneath(
        dir,
        &path,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY,
        libc::RESOLVE_NO_XDEV,
    )?;
    let file = File::from(fd);
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("expected a regular file at {path:?}"),
        ));
    }
    Ok(file)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileIdentity {
    pub mount_id: u64,
    pub device: u64,
    pub inode: u64,
    pub birth_time: Option<(i64, u32)>,
}

impl FileIdentity {
    /// Kernel mount IDs distinguish bind mounts. Device numbers also catch btrfs subvolumes.
    pub fn same_mount(self, other: Self) -> bool {
        self.mount_id == other.mount_id && self.device == other.device
    }
}

/// Identity for checks during one run. Device and mount IDs can change across boots.
pub fn identity(fd: BorrowedFd<'_>) -> io::Result<FileIdentity> {
    let mut stat = MaybeUninit::<libc::statx>::zeroed();
    let required = libc::STATX_MNT_ID | libc::STATX_INO;
    // SAFETY: the held fd and empty path select the object and stat has space for libc::statx.
    let result = unsafe {
        libc::statx(
            fd.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            required | libc::STATX_BTIME,
            stat.as_mut_ptr(),
        )
    };
    check(result, "statx identity")?;
    // SAFETY: the output was zeroed and statx succeeded.
    let stat = unsafe { stat.assume_init() };
    if stat.stx_mask & required != required {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "statx mount or inode identity unsupported",
        ));
    }
    Ok(FileIdentity {
        mount_id: stat.stx_mnt_id,
        device: libc::makedev(stat.stx_dev_major, stat.stx_dev_minor),
        inode: stat.stx_ino,
        birth_time: (stat.stx_mask & libc::STATX_BTIME != 0).then_some((stat.stx_btime.tv_sec, stat.stx_btime.tv_nsec)),
    })
}

#[derive(Debug, Eq, PartialEq)]
pub struct FileHandle {
    pub bytes: Vec<u8>,
    pub handle_type: libc::c_int,
    /// Mount ID for the current namespace. Persist the filesystem UUID with the handle bytes.
    pub mount_id: libc::c_int,
}

/// Read the opaque filesystem handle for an already opened object.
pub fn file_handle(fd: BorrowedFd<'_>) -> io::Result<FileHandle> {
    #[repr(C)]
    struct HandleBuffer {
        header: libc::file_handle,
        bytes: [u8; libc::MAX_HANDLE_SZ as usize],
    }
    let mut handle = HandleBuffer {
        header: libc::file_handle {
            handle_bytes: libc::MAX_HANDLE_SZ as libc::c_uint,
            handle_type: 0,
            f_handle: [],
        },
        bytes: [0; libc::MAX_HANDLE_SZ as usize],
    };
    let mut mount_id = 0;
    // SAFETY: the C-layout buffer has the advertised trailing storage and mount_id is writable.
    let result = unsafe {
        libc::name_to_handle_at(
            fd.as_raw_fd(),
            c"".as_ptr(),
            (&raw mut handle).cast(),
            &mut mount_id,
            libc::AT_EMPTY_PATH,
        )
    };
    if result == -1 {
        let error = io::Error::last_os_error();
        return Err(match error.raw_os_error() {
            Some(libc::EOPNOTSUPP | libc::ENOSYS | libc::EOVERFLOW) => {
                io::Error::new(io::ErrorKind::Unsupported, format!("filesystem handles unavailable: {error}"))
            }
            _ => os_error("name_to_handle_at", error),
        });
    }
    let Some(bytes) = handle.bytes.get(..handle.header.handle_bytes as usize) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "filesystem handle length exceeded MAX_HANDLE_SZ",
        ));
    };
    Ok(FileHandle {
        bytes: bytes.to_vec(),
        handle_type: handle.header.handle_type,
        mount_id,
    })
}

/// Rename a staged object only if the target name is absent. Sync parents after publication.
pub fn rename_noreplace(from_dir: BorrowedFd<'_>, from: &OsStr, to_dir: BorrowedFd<'_>, to: &OsStr) -> io::Result<()> {
    rename_synced(from_dir, from, to_dir, to, false)
}

/// Rename a staged object over the target name, then sync both parents. Use only for files the Hub
/// alone writes. A file another program may hold open goes through `replace_unwritten`.
pub fn rename_replace(from_dir: BorrowedFd<'_>, from: &OsStr, to_dir: BorrowedFd<'_>, to: &OsStr) -> io::Result<()> {
    rename_synced(from_dir, from, to_dir, to, true)
}

fn rename_synced(from_dir: BorrowedFd<'_>, from: &OsStr, to_dir: BorrowedFd<'_>, to: &OsStr, replace: bool) -> io::Result<()> {
    let from = leaf_name(from)?;
    let to = leaf_name(to)?;
    let source_parent = identity(from_dir)?;
    let target_parent = identity(to_dir)?;
    if !source_parent.same_mount(target_parent) {
        return Err(io::Error::new(
            io::ErrorKind::CrossesDevices,
            "staging and target are on different mounts",
        ));
    }
    if replace {
        // SAFETY: both directory descriptors and both C strings are live.
        let result = unsafe { libc::renameat(from_dir.as_raw_fd(), from.as_ptr(), to_dir.as_raw_fd(), to.as_ptr()) };
        check(result, "rename publication")?;
    } else {
        rename_noreplace_at(from_dir, &from, to_dir, &to)?;
    }
    sync_dir(to_dir)?;
    if source_parent != target_parent {
        sync_dir(from_dir)?;
    }
    Ok(())
}

fn rename_noreplace_at(from_dir: BorrowedFd<'_>, from: &CStr, to_dir: BorrowedFd<'_>, to: &CStr) -> io::Result<()> {
    // SAFETY: both directory descriptors and both C strings are live.
    let result = unsafe {
        libc::renameat2(
            from_dir.as_raw_fd(),
            from.as_ptr(),
            to_dir.as_raw_fd(),
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == -1 {
        let error = io::Error::last_os_error();
        return Err(match error.raw_os_error() {
            Some(libc::EEXIST | libc::ENOTEMPTY) => io::Error::new(io::ErrorKind::AlreadyExists, "publication target exists"),
            Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP) => io::Error::new(
                io::ErrorKind::Unsupported,
                format!("renameat2 no-replace publication unsupported: {error}"),
            ),
            _ => os_error("renameat2 no-replace publication", error),
        });
    }
    Ok(())
}

fn exchange_at(dir: BorrowedFd<'_>, one: &CStr, other: &CStr) -> io::Result<()> {
    // SAFETY: the directory descriptor and both C strings are live.
    let result = unsafe {
        libc::renameat2(
            dir.as_raw_fd(),
            one.as_ptr(),
            dir.as_raw_fd(),
            other.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if result == -1 {
        let error = io::Error::last_os_error();
        return Err(match error.raw_os_error() {
            Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP) => {
                io::Error::new(io::ErrorKind::Unsupported, format!("renameat2 exchange unsupported: {error}"))
            }
            _ => os_error("renameat2 exchange", error),
        });
    }
    Ok(())
}

pub(super) fn random_id() -> io::Result<[u8; 16]> {
    let mut id = [0; 16];
    SystemRandom::new()
        .fill(&mut id)
        .map_err(|_| io::Error::other("random identifier unavailable"))?;
    Ok(id)
}

fn sync_dir(dir: BorrowedFd<'_>) -> io::Result<()> {
    loop {
        // SAFETY: dir is held and open for reading.
        if unsafe { libc::fsync(dir.as_raw_fd()) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(os_error("sync publication directory", error));
        }
    }
}

struct StagedFile<'fd> {
    dir: BorrowedFd<'fd>,
    name: CString,
    file: File,
    published: bool,
}

impl StagedFile<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.file.write_all(bytes)?;
        self.file.sync_all()
    }
}

impl Drop for StagedFile<'_> {
    fn drop(&mut self) {
        if !self.published {
            // SAFETY: the borrowed dir and staging name are valid for the call.
            unsafe { libc::unlinkat(self.dir.as_raw_fd(), self.name.as_ptr(), 0) };
        }
    }
}

/// Name prefix of an exclusive publication sibling. `sweep_staged` removes ones a crash left.
pub const STAGE_PREFIX: &str = ".arkhub-stage-";

// A process killed between writing and renaming leaves a .arkhub-stage-* sibling (mode 0600 for keys
// in the owner-only key directory). Start-up and the first write to a folder call `sweep_staged`.
fn stage(dir: BorrowedFd<'_>, mode: u32) -> io::Result<StagedFile<'_>> {
    let id = u128::from_ne_bytes(random_id()?);
    let name = CString::new(format!("{STAGE_PREFIX}{id:032x}")).unwrap();
    // SAFETY: name is a single C string component and a mode accompanies O_CREAT.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            0o600 as libc::mode_t,
        )
    };
    check(fd, "create exclusive publication sibling")?;
    // SAFETY: openat returned a new, owned file descriptor.
    let file = unsafe { File::from_raw_fd(fd) };
    let staging = StagedFile {
        dir,
        name,
        file,
        published: false,
    };
    staging.file.set_permissions(Permissions::from_mode(mode))?;
    if staging.file.metadata()?.mode() & 0o7777 != mode & 0o7777 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "filesystem did not set the staging mode",
        ));
    }
    Ok(staging)
}

/// Publish a new regular file durably. An existing target is left intact.
pub fn create_file(dir: BorrowedFd<'_>, name: &OsStr, bytes: &[u8], mode: u32) -> io::Result<()> {
    let target = leaf_name(name)?;
    let mut staging = stage(dir, mode)?;
    staging.write(bytes)?;
    rename_noreplace_at(dir, &staging.name, dir, &target)?;
    staging.published = true;
    sync_dir(dir)
}

fn require_no_access_acl(file: &File, message: &'static str) -> io::Result<()> {
    // SAFETY: the fd is held and a zero-sized query needs no output buffer.
    let acl = unsafe { libc::fgetxattr(file.as_raw_fd(), c"system.posix_acl_access".as_ptr(), std::ptr::null_mut(), 0) };
    if acl >= 0 || !matches!(io::Error::last_os_error().raw_os_error(), Some(libc::ENODATA | libc::ENOTSUP)) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, message));
    }
    Ok(())
}

/// Replace an existing regular file under a write lease. The target directory must be writable
/// only by trusted writers. Supply newly created ancestors' parents from nearest to farthest.
pub fn replace_file(
    dir: BorrowedFd<'_>,
    name: &OsStr,
    bytes: &[u8],
    mode: u32,
    created_ancestors_parents: &[BorrowedFd<'_>],
) -> io::Result<()> {
    let target = leaf_name(name)?;
    let old = open_regular(dir, Path::new(name))?;
    let before = old.metadata()?;
    if mode & !before.mode() & 0o7777 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "replacement would widen the file mode",
        ));
    }
    let mut staging = stage(dir, mode)?;
    // An ACL makes the old group mode bits a mask instead of the owning group's permissions.
    require_no_access_acl(&old, "cannot verify that the old file has no POSIX access ACL")?;
    let staged = staging.file.metadata()?;
    if (staged.uid(), staged.gid()) != (before.uid(), before.gid()) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "replacement would change the file owner or group",
        ));
    }
    require_no_access_acl(&staging.file, "cannot verify that the replacement has no POSIX access ACL")?;
    staging.write(bytes)?;
    with_write_lease_at(dir, &target, old, &before, |_| {
        // SAFETY: both names are single C string components and dir stays open.
        check(
            unsafe { libc::renameat(dir.as_raw_fd(), staging.name.as_ptr(), dir.as_raw_fd(), target.as_ptr()) },
            "replace publication target",
        )
    })?;
    staging.published = true;
    sync_dir(dir)?;
    for &parent in created_ancestors_parents {
        sync_dir(parent)?;
    }
    Ok(())
}

/// Publish a Hub-private file below a held directory: a new name, or with `replace` over the old
/// one. `verify` reads the staged bytes back through a fresh descriptor before they are published.
pub fn publish_at(
    dir: BorrowedFd<'_>,
    name: &OsStr,
    bytes: &[u8],
    mode: u32,
    replace: bool,
    verify: impl FnOnce(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let target = leaf_name(name)?;
    let mut staging = stage(dir, mode)?;
    staging.write(bytes)?;
    let mut written = Vec::with_capacity(bytes.len());
    open_regular(dir, Path::new(OsStr::from_bytes(staging.name.as_bytes())))?.read_to_end(&mut written)?;
    verify(&written)?;
    if replace {
        // SAFETY: both names are single C string components and dir stays open.
        let result = unsafe { libc::renameat(dir.as_raw_fd(), staging.name.as_ptr(), dir.as_raw_fd(), target.as_ptr()) };
        check(result, "replace publication target")?;
    } else {
        rename_noreplace_at(dir, &staging.name, dir, &target)?;
    }
    staging.published = true;
    sync_dir(dir)
}

/// Replace an existing regular file only while no other process has it open for writing. A read
/// lease proves that, and makes a writer's later open wait or fail until the lease goes. `verify`
/// reads the old bytes through the leased descriptor, so nothing can change them between that check
/// and the swap. The swap is an exchange: when the lease broke meanwhile, the old file is put back
/// and the result is "file in use". Keep `verify` to small files: the lease lasts as long as it.
/// The replacement keeps only the old owner read and write bits, so it is owner-only and never wider.
pub fn replace_unwritten(dir: BorrowedFd<'_>, name: &OsStr, bytes: &[u8], verify: impl FnOnce(&File) -> io::Result<()>) -> io::Result<()> {
    let target = leaf_name(name)?;
    let old = open_regular(dir, Path::new(name))?;
    let before = old.metadata()?;
    if !identity(dir)?.same_mount(identity(old.as_fd())?) {
        return Err(io::Error::new(
            io::ErrorKind::CrossesDevices,
            "leased file crosses a mount boundary",
        ));
    }
    let mut staging = stage(dir, before.mode() & 0o600)?;
    staging.write(bytes)?;
    let staged = staging.name.clone();
    let mut stranded = false;
    let swapped = with_lease(old, LeaseKind::Read, |file| {
        if current_lease(file)? != libc::F_RDLCK {
            return Err(in_use());
        }
        verify(file)?;
        let current = file.metadata()?;
        let named = stat_at(dir, name)?;
        if named.st_mode & libc::S_IFMT != libc::S_IFREG || (named.st_dev, named.st_ino) != (current.dev(), current.ino()) {
            return Err(io::Error::other("leased filename or file changed"));
        }
        exchange_at(dir, &staged, &target)?;
        if current_lease(file)? == libc::F_RDLCK {
            return Ok(());
        }
        // A writer opened the old file after the check. Give it the old file back under its name.
        exchange_at(dir, &staged, &target).map_err(|error| {
            stranded = true;
            io::Error::other(format!(
                "a writer opened the file during replacement and the old file stays as {staged:?}: {error}"
            ))
        })?;
        Err(in_use())
    });
    // After a swap the staging name holds the old file, which goes as the staging file is dropped.
    // One left stranded by a failed swap back is the only copy of the old file, so it stays.
    staging.published = stranded;
    drop(staging);
    swapped?;
    sync_dir(dir)
}

/// Open a directory by its full path for use as the parent of descriptor-relative work, with its leaf name.
/// The path up to here is the operator's, so its links are followed. Only what lies below is held to
/// `child_dir`'s rules.
pub fn open_parent(path: &Path) -> io::Result<(File, &OsStr)> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} has no parent folder", path.display()),
        ));
    };
    let parent = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(parent)?;
    Ok((dir, name))
}

/// Open the folder `name` directly below `dir`, making it (mode 0700) first with `create`. A link,
/// a mount or anything that is not a folder by that name is refused, never followed.
pub fn child_dir(dir: BorrowedFd<'_>, name: &OsStr, create: bool) -> io::Result<OwnedFd> {
    let leaf = leaf_name(name)?;
    if create {
        // SAFETY: dir is held and leaf is a single C string component.
        let result = unsafe { libc::mkdirat(dir.as_raw_fd(), leaf.as_ptr(), 0o700) };
        if result == -1 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EEXIST) {
                return Err(os_error("create folder", error));
            }
        }
    }
    open_dir(dir, Path::new(name)).map_err(|error| {
        if stat_at(dir, name).is_ok_and(|stat| stat.st_mode & libc::S_IFMT == libc::S_IFLNK) {
            io::Error::new(io::ErrorKind::InvalidInput, format!("{name:?} is a link, which is never followed"))
        } else {
            error
        }
    })
}

/// The entries of a held directory, without following any of them.
pub fn entries(dir: BorrowedFd<'_>) -> io::Result<Vec<std::fs::DirEntry>> {
    // The magic link reaches the held directory itself, whatever its name now leads to.
    std::fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))?.collect()
}

/// The status of `name` in `dir` without following a link.
pub fn stat_at(dir: BorrowedFd<'_>, name: &OsStr) -> io::Result<libc::stat> {
    let leaf = leaf_name(name)?;
    let mut stat = MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: dir and leaf are live and stat points at space for fstatat's result.
    let result = unsafe { libc::fstatat(dir.as_raw_fd(), leaf.as_ptr(), stat.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW) };
    check(result, "fstatat")?;
    // SAFETY: fstatat initialized stat on success.
    Ok(unsafe { stat.assume_init() })
}

/// Remove the name of a Hub-private regular file in `dir`. A folder or a link by that name stays.
pub fn unlink_at(dir: BorrowedFd<'_>, name: &OsStr) -> io::Result<()> {
    let leaf = leaf_name(name)?;
    let stat = stat_at(dir, name)?;
    if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name:?} is not a regular file"),
        ));
    }
    // SAFETY: dir and leaf are live.
    check(unsafe { libc::unlinkat(dir.as_raw_fd(), leaf.as_ptr(), 0) }, "unlink")
}

/// Whether `name` is one `stage` makes: the prefix and 32 lower-case hex digits.
fn is_stage_name(name: &OsStr) -> bool {
    name.as_bytes()
        .strip_prefix(STAGE_PREFIX.as_bytes())
        .is_some_and(|id| id.len() == 32 && id.iter().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte)))
}

/// Remove publication siblings a crash left in `dir`: regular files named as `stage` names them,
/// unchanged for at least `older_than`. A live stage lasts milliseconds. Returns how many went.
pub fn sweep_staged(dir: BorrowedFd<'_>, older_than: std::time::Duration) -> io::Result<usize> {
    let now = std::time::SystemTime::now();
    let mut removed = 0;
    for entry in entries(dir)? {
        let name = entry.file_name();
        if !is_stage_name(&name) {
            continue;
        }
        let Ok(stat) = stat_at(dir, &name) else { continue };
        let changed =
            std::time::UNIX_EPOCH + std::time::Duration::new(stat.st_mtime.max(0) as u64, stat.st_mtime_nsec.clamp(0, 999_999_999) as u32);
        let old = now.duration_since(changed).is_ok_and(|age| age >= older_than);
        if stat.st_mode & libc::S_IFMT == libc::S_IFREG && old && unlink_at(dir, &name).is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}

/// `sweep_staged` for a folder named by its path. A folder that is missing or a link is left alone.
pub fn sweep_staged_in(folder: &Path, older_than: std::time::Duration) -> io::Result<usize> {
    let (parent, name) = open_parent(folder)?;
    let dir = child_dir(parent.as_fd(), name, false)?;
    sweep_staged(dir.as_fd(), older_than)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::linux::lease::tests::retry_lease;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    pub(in crate::linux) struct TempDir(pub PathBuf);

    impl TempDir {
        pub(in crate::linux) fn in_dir(parent: &Path) -> Self {
            let id = u128::from_ne_bytes(random_id().unwrap());
            let temp = parent.join(format!("arkhub-linux-{id:032x}"));
            fs::create_dir(&temp).unwrap();
            Self(temp)
        }

        pub(in crate::linux) fn open(&self) -> File {
            File::open(&self.0).unwrap()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn noreplace_preserves_existing_file_and_nonempty_directory() {
        for parent in [std::env::temp_dir(), PathBuf::from("/dev/shm")] {
            let temp = TempDir::in_dir(&parent);
            let dir = temp.open();
            fs::write(temp.0.join("source"), b"new").unwrap();
            fs::write(temp.0.join("target"), b"old").unwrap();
            let rename = |from, to| rename_noreplace(dir.as_fd(), OsStr::new(from), dir.as_fd(), OsStr::new(to));
            assert_eq!(rename("source", "target").unwrap_err().kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(fs::read(temp.0.join("target")).unwrap(), b"old");
            assert_eq!(fs::read(temp.0.join("source")).unwrap(), b"new");
            rename("source", "new").unwrap();
            assert_eq!(fs::read(temp.0.join("new")).unwrap(), b"new");

            fs::create_dir(temp.0.join("source-dir")).unwrap();
            fs::create_dir(temp.0.join("target-dir")).unwrap();
            fs::write(temp.0.join("target-dir/child"), b"keep").unwrap();
            assert_eq!(rename("source-dir", "target-dir").unwrap_err().kind(), io::ErrorKind::AlreadyExists);
            assert!(temp.0.join("source-dir").is_dir());
            assert!(temp.0.join("target-dir/child").is_file());
        }
    }

    #[test]
    fn replacement_publishes_bytes_and_mode() {
        for parent in [std::env::temp_dir(), PathBuf::from("/dev/shm")] {
            let temp = TempDir::in_dir(&parent);
            fs::create_dir(temp.0.join("child")).unwrap();
            let root = temp.open();
            let dir = open_dir(root.as_fd(), Path::new("child")).unwrap();
            let path = temp.0.join("child/settings");
            fs::write(&path, "old").unwrap();
            fs::set_permissions(&path, Permissions::from_mode(0o640)).unwrap();
            let old_inode = fs::metadata(&path).unwrap().ino();
            retry_lease(|| replace_file(dir.as_fd(), OsStr::new("settings"), b"new", 0o600, &[root.as_fd()])).unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"new");
            let meta = fs::metadata(&path).unwrap();
            assert_eq!(meta.mode() & 0o7777, 0o600);
            assert_ne!(meta.ino(), old_inode);
            assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        }
    }

    #[test]
    fn replacement_refuses_wider_mode_and_removes_staging() {
        let temp = TempDir::in_dir(&std::env::temp_dir());
        let dir = temp.open();
        create_file(dir.as_fd(), OsStr::new("settings"), b"old", 0o600).unwrap();
        let error = replace_file(dir.as_fd(), OsStr::new("settings"), b"new", 0o640, &[]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read(temp.0.join("settings")).unwrap(), b"old");
        assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 1);
    }

    #[test]
    fn replacement_refuses_old_access_acl_and_removes_staging() {
        let temp = TempDir::in_dir(&std::env::temp_dir());
        let dir = temp.open();
        let path = temp.0.join("settings");
        create_file(dir.as_fd(), OsStr::new("settings"), b"old", 0o600).unwrap();
        let other_uid = u32::from(fs::metadata(&path).unwrap().uid() == 0);
        let status = std::process::Command::new("setfacl")
            .args(["-m", &format!("u:{other_uid}:r--")])
            .arg(&path)
            .status();
        if status.as_ref().is_err_and(|error| error.kind() == io::ErrorKind::NotFound) {
            eprintln!("skipping: setfacl is not installed");
            return;
        }
        assert!(status.unwrap().success());
        let error = retry_lease(|| replace_file(dir.as_fd(), OsStr::new("settings"), b"new", 0o640, &[])).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read(&path).unwrap(), b"old");
        let mut entries = fs::read_dir(&temp.0).unwrap();
        assert_eq!(entries.next().unwrap().unwrap().file_name(), "settings");
        assert!(entries.next().is_none());
    }

    #[test]
    fn openat2_refuses_nested_mount_below_a_held_directory() {
        let root = File::open("/").unwrap();
        let path = Path::new("proc");
        let proc = File::open("/proc").unwrap();
        if identity(root.as_fd()).unwrap().mount_id == identity(proc.as_fd()).unwrap().mount_id {
            eprintln!("skipping: / and /proc share a mount ID");
            return;
        }
        assert_eq!(open_dir(root.as_fd(), path).unwrap_err().kind(), io::ErrorKind::CrossesDevices);
        assert_eq!(
            open_regular(root.as_fd(), Path::new("proc/version")).unwrap_err().kind(),
            io::ErrorKind::CrossesDevices
        );
        let configured = open_configured_root(root.as_fd(), path).unwrap();
        assert_eq!(identity(configured.as_fd()).unwrap(), identity(proc.as_fd()).unwrap());
    }

    #[test]
    fn openat2_refuses_parent_nul_and_symlink_components() {
        let temp = TempDir::in_dir(&std::env::temp_dir());
        let dir = temp.open();
        fs::create_dir(temp.0.join("real")).unwrap();
        fs::write(temp.0.join("real/file"), b"").unwrap();
        symlink("real", temp.0.join("link")).unwrap();
        for path in ["../x", "real/../real/file", "real/fi\0le"] {
            assert_eq!(
                open_regular(dir.as_fd(), Path::new(path)).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert!(open_regular(dir.as_fd(), Path::new("link/file")).is_err());
        assert!(open_regular(dir.as_fd(), Path::new("real/file")).is_ok());
    }

    #[test]
    fn fifo_open_returns_without_a_writer() {
        let temp = TempDir::in_dir(&std::env::temp_dir());
        let dir = temp.open();
        // SAFETY: the directory fd is held and the name is a single C string component.
        check(unsafe { libc::mkfifoat(dir.as_raw_fd(), c"fifo".as_ptr(), 0o600) }, "mkfifoat").unwrap();
        let (send, recv) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let kind = open_regular(dir.as_fd(), Path::new("fifo")).unwrap_err().kind();
            send.send(kind).unwrap();
        });
        assert_eq!(
            recv.recv_timeout(std::time::Duration::from_secs(5)).unwrap(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn mount_comparison_requires_mount_id_and_device() {
        let temp = TempDir::in_dir(&std::env::temp_dir());
        let dir = temp.open();
        let shm = File::open("/dev/shm").unwrap();
        let ext = identity(dir.as_fd()).unwrap();
        let shm = identity(shm.as_fd()).unwrap();
        assert_ne!(ext.mount_id, shm.mount_id);
        assert_ne!(ext.device, shm.device);
        assert!(!ext.same_mount(shm));
        assert!(!ext.same_mount(FileIdentity {
            mount_id: shm.mount_id,
            ..ext
        }));
        assert!(!ext.same_mount(FileIdentity { device: shm.device, ..ext }));
        assert_eq!(ext.device, dir.metadata().unwrap().dev());
        assert_eq!(ext.inode, dir.metadata().unwrap().ino());
        assert!(ext.same_mount(identity(dir.as_fd()).unwrap()));
    }

    /// A child process that opens `path` for appending and waits for a line on stdin before exiting.
    fn writer(path: &Path, wait_for_open: bool) -> std::process::Child {
        use std::io::{BufRead, BufReader};
        let mut child = std::process::Command::new("sh")
            .args(["-ec", r#"exec 3>>"$1"; printf 'ready\n'; read -r _"#, "sh"])
            .arg(path)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        if wait_for_open {
            let mut line = String::new();
            BufReader::new(child.stdout.as_mut().unwrap()).read_line(&mut line).unwrap();
            assert_eq!(line.trim_end(), "ready");
        }
        child
    }

    #[test]
    fn replace_unwritten_checks_and_swaps_under_a_read_lease() {
        let temp = TempDir::in_dir(&std::env::temp_dir());
        let dir = temp.open();
        let path = temp.0.join("Game.ini");
        fs::write(&path, b"old").unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o640)).unwrap();
        // A reader doesn't stop the replacement, and the check reads the old bytes through the lease.
        let reader = File::open(&path).unwrap();
        let mut seen = Vec::new();
        retry_lease(|| {
            replace_unwritten(dir.as_fd(), OsStr::new("Game.ini"), b"new", |mut file| {
                seen.clear();
                file.read_to_end(&mut seen).map(|_| ())
            })
        })
        .unwrap();
        drop(reader);
        assert_eq!(seen, b"old");
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o600, "owner-only, never wider");
        assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 1, "the old file and staging are gone");

        // A writer holding it open keeps it as it is, and the result is "file in use".
        let mut held = writer(&path, true);
        let error = replace_unwritten(dir.as_fd(), OsStr::new("Game.ini"), b"newer", |_| Ok(())).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 1);
        let _ = held.kill();
        let _ = held.wait();

        // A failed check changes nothing.
        let error = retry_lease(|| replace_unwritten(dir.as_fd(), OsStr::new("Game.ini"), b"newer", |_| Err(io::Error::other("changed"))))
            .unwrap_err();
        assert_eq!(error.to_string(), "changed");
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 1);
    }

    #[test]
    fn replace_unwritten_puts_the_old_file_back_when_a_writer_opens_after_the_check() {
        let temp = TempDir::in_dir(&std::env::temp_dir());
        let dir = temp.open();
        let path = temp.0.join("Game.ini");
        fs::write(&path, b"old").unwrap();
        let mut late = None;
        let error = retry_lease(|| {
            replace_unwritten(dir.as_fd(), OsStr::new("Game.ini"), b"new", |file| {
                // The writer's open breaks the lease and then waits for it to go.
                late = Some(writer(&path, false));
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while current_lease(file)? == libc::F_RDLCK {
                    assert!(std::time::Instant::now() < deadline, "the writer never broke the lease");
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Ok(())
            })
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(fs::read(&path).unwrap(), b"old", "the old file is back under its name");
        assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 1);
        let mut late = late.unwrap();
        let _ = late.kill();
        let _ = late.wait();
    }

    #[test]
    fn child_dir_never_follows_a_link_and_makes_a_private_folder() {
        let temp = TempDir::in_dir(&std::env::temp_dir());
        let dir = temp.open();
        fs::create_dir(temp.0.join("elsewhere")).unwrap();
        symlink("elsewhere", temp.0.join("linked")).unwrap();
        let error = child_dir(dir.as_fd(), OsStr::new("linked"), true).unwrap_err();
        assert_eq!(error.to_string(), "\"linked\" is a link, which is never followed");
        let made = child_dir(dir.as_fd(), OsStr::new("made"), true).unwrap();
        assert_eq!(fs::metadata(temp.0.join("made")).unwrap().mode() & 0o777, 0o700);
        assert_eq!(
            identity(made.as_fd()).unwrap().inode,
            fs::metadata(temp.0.join("made")).unwrap().ino()
        );
        child_dir(dir.as_fd(), OsStr::new("made"), true).unwrap();
    }

    #[test]
    fn sweep_removes_only_stage_files_left_long_enough() {
        let temp = TempDir::in_dir(&std::env::temp_dir());
        let dir = temp.open();
        let old = format!("{STAGE_PREFIX}{:032x}", 1);
        let fresh = format!("{STAGE_PREFIX}{:032x}", 2);
        for name in [old.as_str(), fresh.as_str(), ".arkhub-stage-short", "settings"] {
            fs::write(temp.0.join(name), b"secret").unwrap();
        }
        let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        for name in [old.as_str(), ".arkhub-stage-short", "settings"] {
            File::options()
                .write(true)
                .open(temp.0.join(name))
                .unwrap()
                .set_modified(hour_ago)
                .unwrap();
        }
        let linked = format!("{STAGE_PREFIX}{:032x}", 3);
        symlink("settings", temp.0.join(&linked)).unwrap();
        let folder = format!("{STAGE_PREFIX}{:032x}", 4);
        fs::create_dir(temp.0.join(&folder)).unwrap();
        assert_eq!(sweep_staged(dir.as_fd(), std::time::Duration::from_secs(600)).unwrap(), 1);
        assert!(!temp.0.join(&old).exists());
        for kept in [fresh.as_str(), ".arkhub-stage-short", "settings", folder.as_str()] {
            assert!(temp.0.join(kept).exists(), "{kept} stays");
        }
        assert!(fs::symlink_metadata(temp.0.join(&linked)).is_ok());
        assert_eq!(sweep_staged_in(&temp.0, std::time::Duration::ZERO).unwrap(), 1);
        assert!(!temp.0.join(&fresh).exists());
    }

    /// A temp folder with file handles: the system's, or tmpfs where that is overlay (containers),
    /// which the Hub refuses for game data for this very reason.
    fn game_data_temp() -> std::path::PathBuf {
        let temp = std::env::temp_dir();
        match game_data_filesystem(&temp) {
            Err(error) if error.to_string().contains("overlayfs") => std::path::PathBuf::from("/dev/shm"),
            _ => temp,
        }
    }

    #[test]
    fn game_data_is_refused_on_filesystems_that_cannot_hold_it() {
        // overlay, NFS, CIFS, FAT, exFAT, FUSE, and unqualified tmpfs and ZFS.
        for magic in [
            0x794c_7630,
            0x6969,
            0xff53_4d42,
            0x4d44,
            0x2011_bab0,
            0x6573_5546,
            0x0102_1994,
            0x2fc1_2fc1,
        ] {
            assert!(refused_filesystem(magic).is_some(), "{magic:x}");
        }
        // ext4, xfs and btrfs.
        for magic in [0xef53, 0x5846_5342, 0x9123_683e] {
            assert_eq!(refused_filesystem(magic), None, "{magic:x}");
        }
        assert_eq!(
            game_data_filesystem(Path::new("/nonexistent-hub")).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        let temp = std::env::temp_dir();
        // Where overlay is refused here, the reason holds: it gives no file handles.
        if game_data_filesystem(&temp).is_err_and(|error| error.to_string().contains("overlayfs")) {
            let dir = TempDir::in_dir(&temp);
            fs::write(dir.0.join("f"), b"").unwrap();
            let file = File::open(dir.0.join("f")).unwrap();
            assert_eq!(file_handle(file.as_fd()).unwrap_err().kind(), io::ErrorKind::Unsupported);
        }
    }

    #[test]
    fn handle_follows_held_descriptor_and_proc_has_no_handle() {
        let temp = TempDir::in_dir(&game_data_temp());
        let dir = temp.open();
        fs::write(temp.0.join("old"), b"").unwrap();
        let file = open_regular(dir.as_fd(), Path::new("old")).unwrap();
        let handle = file_handle(file.as_fd()).unwrap();
        assert!(!handle.bytes.is_empty());
        assert_eq!(handle.mount_id as u64, identity(file.as_fd()).unwrap().mount_id);
        fs::rename(temp.0.join("old"), temp.0.join("new")).unwrap();
        let reopened = open_regular(dir.as_fd(), Path::new("new")).unwrap();
        assert_eq!(file_handle(reopened.as_fd()).unwrap(), handle);
        let proc = File::open("/proc").unwrap();
        assert_eq!(file_handle(proc.as_fd()).unwrap_err().kind(), io::ErrorKind::Unsupported);
    }

    #[test]
    fn unlink_at_removes_regular_files_and_leaves_links_and_folders() {
        let temp = TempDir::in_dir(&std::env::temp_dir());
        let dir = temp.open();
        fs::write(temp.0.join("real"), b"data").unwrap();
        symlink("real", temp.0.join("link")).unwrap();
        fs::create_dir(temp.0.join("folder")).unwrap();

        assert_eq!(
            unlink_at(dir.as_fd(), OsStr::new("link")).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(fs::symlink_metadata(temp.0.join("link")).is_ok());
        assert_eq!(
            unlink_at(dir.as_fd(), OsStr::new("folder")).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(temp.0.join("folder").is_dir());
        unlink_at(dir.as_fd(), OsStr::new("real")).unwrap();
        assert!(!temp.0.join("real").exists());
    }
}
