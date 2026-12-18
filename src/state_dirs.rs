//! Linux host locations (LINUX_RELEASE_PLAN.md "Host behavior that the implementation must preserve").
use std::ffi::OsString;
use std::path::PathBuf;

#[cfg(target_os = "linux")]
pub(crate) fn open_dir_no_symlinks(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::ffi::CString;
    use std::io;
    use std::os::{fd::FromRawFd, unix::ffi::OsStrExt};

    let name = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: open_how is an integer-only kernel ABI struct, with reserved fields zeroed.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) as u64;
    how.resolve = libc::RESOLVE_NO_SYMLINKS;
    // SAFETY: Both input buffers are live and the kernel only reads them.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            libc::AT_FDCWD,
            name.as_ptr(),
            &raw const how,
            size_of::<libc::open_how>(),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat2 returned a new, owned descriptor.
    Ok(unsafe { std::fs::File::from_raw_fd(fd as libc::c_int) })
}

/// Resolve the Linux Hub service account's UID (`arkhub`), if present on this host.
#[cfg(target_os = "linux")]
pub(crate) fn service_uid() -> Option<libc::uid_t> {
    let mut buffer = [0 as libc::c_char; 4096];
    let mut passwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut result = std::ptr::null_mut();
    // SAFETY: The user name is a static NUL-terminated C string and passwd/buffer stay live through the call.
    let status = unsafe {
        libc::getpwnam_r(
            c"arkhub".as_ptr(),
            passwd.as_mut_ptr(),
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut result,
        )
    };
    if status == 0 && !result.is_null() {
        // SAFETY: result points to the initialized passwd struct populated by getpwnam_r.
        Some(unsafe { (*result).pw_uid })
    } else {
        None
    }
}

#[cfg(all(target_os = "linux", any(feature = "headless", test)))]
pub(crate) fn open_runtime_dir(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::io;
    use std::os::{fd::AsRawFd, unix::fs::MetadataExt};

    let dir = open_dir_no_symlinks(path)?;
    let metadata = dir.metadata()?;
    // SAFETY: geteuid has no preconditions.
    if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o022 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the runtime directory must be owned by the daemon and writable only by its owner",
        ));
    }
    // A default ACL would override the process umask when the kernel creates the socket.
    // SAFETY: With a null buffer and size zero this call only queries the attribute's length.
    let acl = unsafe { libc::fgetxattr(dir.as_raw_fd(), c"system.posix_acl_default".as_ptr(), std::ptr::null_mut(), 0) };
    if acl >= 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the socket runtime directory must not have a default ACL",
        ));
    }
    let error = io::Error::last_os_error();
    if !matches!(error.raw_os_error(), Some(libc::ENODATA | libc::ENOTSUP)) {
        return Err(error);
    }
    Ok(dir)
}

/// The service's state folder, as the unit's `StateDirectory=` makes it.
pub const SERVICE_STATE: &str = "/var/lib/ark-server-hub";
/// The service's runtime folder, as the unit's `RuntimeDirectory=` makes it.
pub const SERVICE_RUNTIME: &str = "/run/ark-server-hub";
pub const SOCKET_NAME: &str = "control.sock";
/// The host's owner-only 32-byte sealing key, kept in the state folder apart from settings and backups.
pub const SEALING_KEY: &str = "sealing.key";

/// A note, holding no secret, that a passphrase-wrapped recovery copy of the key was written and read back.
pub const RECOVERY_NOTE: &str = "sealing.key.recovery";

/// The host's sealing key in `state` (the state folder, `config::data_dir()` in the daemon). Without `create`
/// a missing key is `NotFound`, so an existing envelope is never paired with a new key. With it, the first
/// call creates the key exclusively at mode 0600 through Track E's sealer, and a concurrent creator's key is used.
/// A key is never created while the state folder or its settings history holds values sealed with another
/// key: those would become unreadable for good. The error then names the way back.
#[cfg(target_os = "linux")]
pub(crate) fn sealing_key(state: &std::path::Path, create: bool) -> std::io::Result<crate::linux::sealer::Key> {
    use crate::linux::sealer::Key;
    use std::io::ErrorKind;
    let path = state.join(SEALING_KEY);
    match Key::load(&path) {
        Err(error) if create && error.kind() == ErrorKind::NotFound => {
            if let Some(orphan) = sealed_without_key(state)? {
                // Another process may have made the key and sealed with it since it was looked for: a value is
                // only ever sealed after its key is in place, so a key there now is the one that sealed it.
                return match Key::load(&path) {
                    Err(error) if error.kind() == ErrorKind::NotFound => Err(orphan.error(&path)),
                    loaded => loaded,
                };
            }
            match Key::create(&path) {
                Err(error) if error.kind() == ErrorKind::AlreadyExists => Key::load(&path),
                created => created,
            }
        }
        loaded => loaded,
    }
}

/// Values sealed with a key this host no longer has.
#[cfg(target_os = "linux")]
struct Orphan {
    file: PathBuf,
    key_id: String,
}

#[cfg(target_os = "linux")]
impl Orphan {
    fn error(&self, key: &std::path::Path) -> std::io::Error {
        std::io::Error::other(format!(
            "The sealing key {} is missing, but {} holds secrets sealed with key {}. A new key would leave them unreadable for good, so none was made. Restore the key with `ark-server-hubctl secrets import-key FILE`, or start a new one with `ark-server-hubctl secrets new-key` and enter those secrets again.",
            key.display(),
            self.file.display(),
            self.key_id
        ))
    }
}

/// The first file in `state`, or in its settings history, that holds a Linux envelope.
/// Launch records sit beside each server's saves and are not searched.
#[cfg(target_os = "linux")]
fn sealed_without_key(state: &std::path::Path) -> std::io::Result<Option<Orphan>> {
    use std::io::{ErrorKind, Read};
    use std::os::unix::fs::OpenOptionsExt;
    // Settings are limited to a few MiB, so a larger file is no settings file.
    const MOST: u64 = 64 << 20;
    const PREFIX: &[u8] = b"!ark-hub-linux:v1:aes-256-gcm:";
    for folder in [state.to_path_buf(), state.join(crate::config::COPIES_FOLDER)] {
        let entries = match std::fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let mut names: Vec<_> = entries
            .collect::<std::io::Result<Vec<_>>>()?
            .into_iter()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .map(|entry| entry.path())
            .collect();
        names.sort();
        for path in names {
            if path.file_name().is_some_and(|name| name == SEALING_KEY) {
                continue;
            }
            let file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
                .open(&path)?;
            let metadata = file.metadata()?;
            if !metadata.is_file() || metadata.len() > MOST {
                continue;
            }
            let mut bytes = Vec::new();
            file.take(MOST).read_to_end(&mut bytes)?;
            // A plain value may start with the prefix too; only a key ID and its colon make an envelope.
            let found = bytes.windows(PREFIX.len()).enumerate().find_map(|(at, window)| {
                let id = bytes.get(at + PREFIX.len()..at + PREFIX.len() + 33).filter(|_| window == PREFIX)?;
                (id[..32].iter().all(u8::is_ascii_hexdigit) && id[32] == b':').then(|| String::from_utf8_lossy(&id[..32]).into_owned())
            });
            if let Some(key_id) = found {
                return Ok(Some(Orphan { file: path, key_id }));
            }
        }
    }
    Ok(None)
}

/// Where the sealing key stands for recovery.
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
pub enum Recovery {
    /// No key yet: nothing has been sealed.
    NoKey,
    /// The key exists but no recovery copy of it was verified.
    Unverified { key_id: String },
    /// A recovery copy of this key was written and read back at `verified` (Unix seconds).
    Verified { key_id: String, verified: i64 },
}

/// Whether the state folder's key has a verified recovery copy.
#[cfg(target_os = "linux")]
pub fn recovery(state: &std::path::Path) -> std::io::Result<Recovery> {
    let key = match sealing_key(state, false) {
        Ok(key) => key,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Recovery::NoKey),
        Err(error) => return Err(error),
    };
    let key_id = key.id_hex();
    let note = match std::fs::read_to_string(state.join(RECOVERY_NOTE)) {
        Ok(note) => note,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    let field = |name: &str| note.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix('='));
    match (field("key"), field("verified").and_then(|at| at.parse().ok())) {
        (Some(id), Some(verified)) if id == key_id => Ok(Recovery::Verified { key_id, verified }),
        _ => Ok(Recovery::Unverified { key_id }),
    }
}

/// Writes a passphrase-wrapped copy of the state folder's key to `destination`, which must not exist and
/// must be outside the state folder, reads it back and notes that a verified copy exists. Returns the key ID.
#[cfg(target_os = "linux")]
pub fn export_sealing_key(state: &std::path::Path, destination: &std::path::Path, passphrase: &[u8]) -> std::io::Result<String> {
    let key = sealing_key(state, false)?;
    let inside = |folder: &std::path::Path| {
        let parent = destination
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(std::path::Path::new("."));
        let (Ok(parent), Ok(folder)) = (std::fs::canonicalize(parent), std::fs::canonicalize(folder)) else {
            return false;
        };
        parent.starts_with(folder)
    };
    if inside(state) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Keep the recovery copy outside the state folder, as a copy of that folder must not hold the way to open it.",
        ));
    }
    key.export(destination, passphrase)?;
    if !key.verify_export(destination, passphrase)? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the recovery copy did not read back",
        ));
    }
    note_recovery(state, &key.id_hex())?;
    Ok(key.id_hex())
}

/// Restores the key from a wrapped copy. An identical key already in place is accepted; a different one is refused.
#[cfg(target_os = "linux")]
pub fn import_sealing_key(state: &std::path::Path, source: &std::path::Path, passphrase: &[u8]) -> std::io::Result<String> {
    let key = crate::linux::sealer::Key::import(source, &state.join(SEALING_KEY), passphrase)?;
    // The copy just opened is itself a verified recovery copy of this key.
    note_recovery(state, &key.id_hex())?;
    Ok(key.id_hex())
}

/// Starts a new key on the operator's word, when the old one is lost for good. Values sealed with the old key
/// stay as they are, unreadable, until each is entered again. Returns the new key's ID and the lost key's, if
/// any value still names one. A key in place is never replaced.
#[cfg(target_os = "linux")]
pub fn replace_lost_sealing_key(state: &std::path::Path) -> std::io::Result<(String, Option<String>)> {
    use crate::linux::sealer::Key;
    let path = state.join(SEALING_KEY);
    match Key::load(&path) {
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "A sealing key is in place, so nothing was replaced.",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let lost = sealed_without_key(state)?.map(|orphan| orphan.key_id);
            let key = Key::create(&path)?;
            match std::fs::remove_file(state.join(RECOVERY_NOTE)) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
            Ok((key.id_hex(), lost))
        }
        Err(error) => Err(error),
    }
}

#[cfg(target_os = "linux")]
fn note_recovery(state: &std::path::Path, key_id: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let verified = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let staged = state.join(format!("{RECOVERY_NOTE}.tmp"));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&staged)?;
    write!(file, "key={key_id}\nverified={verified}\n")?;
    file.sync_all()?;
    std::fs::rename(&staged, state.join(RECOVERY_NOTE))?;
    std::fs::File::open(state)?.sync_all()
}

/// What first run and `hubctl doctor` say about the key's recovery copy, or None when nothing is sealed yet.
#[cfg(target_os = "linux")]
pub fn recovery_advice(state: &std::path::Path) -> Option<String> {
    match recovery(state) {
        Ok(Recovery::NoKey) => None,
        Ok(Recovery::Verified { .. }) => None,
        Ok(Recovery::Unverified { key_id }) => Some(format!(
            "No verified recovery copy of sealing key {key_id} exists. Without one, a new machine restores worlds and settings but every saved password, token and key must be entered again. Run `ark-server-hubctl secrets export-key FILE` as the service account and keep FILE outside the backups. A copy of the whole state folder holds the sealing key beside the secrets it opens, the web certificate's key among them, so keep any such copy as private as the passwords."
        )),
        Err(error) => Some(format!("The sealing key's recovery state couldn't be read: {error}")),
    }
}

#[cfg(target_os = "linux")]
pub fn state_dir() -> Result<PathBuf, String> {
    let Some(value) = std::env::var_os("STATE_DIRECTORY") else {
        return Ok(SERVICE_STATE.into());
    };
    let path = PathBuf::from(value);
    if !path.is_absolute() || path.as_os_str().as_encoded_bytes().contains(&b':') {
        return Err("STATE_DIRECTORY must name a single absolute state directory.".into());
    }
    Ok(path)
}

/// The socket `hubd` serves and `hubctl` dials. systemd's `RuntimeDirectory=` sets `$RUNTIME_DIRECTORY`; tests set it too.
pub fn socket_path() -> PathBuf {
    runtime_dir(std::env::var_os("RUNTIME_DIRECTORY")).join(SOCKET_NAME)
}

fn runtime_dir(env: Option<OsString>) -> PathBuf {
    env.map(PathBuf::from)
        .filter(|dir| {
            dir.is_absolute()
                && !dir
                    .components()
                    .any(|component| matches!(component, std::path::Component::ParentDir))
        })
        .unwrap_or_else(|| SERVICE_RUNTIME.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_dir_takes_only_an_absolute_override() {
        assert_eq!(runtime_dir(None), PathBuf::from(SERVICE_RUNTIME));
        assert_eq!(runtime_dir(Some("relative".into())), PathBuf::from(SERVICE_RUNTIME));
        assert_eq!(runtime_dir(Some("/tmp/../hub".into())), PathBuf::from(SERVICE_RUNTIME));
        assert_eq!(runtime_dir(Some("/tmp/hub".into())), PathBuf::from("/tmp/hub"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn open_dir_no_symlinks_opens_real_directories_and_rejects_symlinks() {
        let dir = scratch("open-no-sym");
        let real = dir.join("real");
        let link = dir.join("link");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(open_dir_no_symlinks(&real).is_ok());
        assert_eq!(open_dir_no_symlinks(&link).unwrap_err().raw_os_error(), Some(libc::ELOOP));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sealing_key_is_created_once_owner_only_and_never_replaced() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ash-sealing-{}", crate::config::new_id()));
        std::fs::create_dir(&dir).unwrap();
        assert_eq!(sealing_key(&dir, false).err().unwrap().kind(), std::io::ErrorKind::NotFound);
        let sealed = sealing_key(&dir, true).unwrap().seal("p", "f", "secret").unwrap();
        let file = std::fs::metadata(dir.join(SEALING_KEY)).unwrap();
        assert_eq!((file.len(), file.permissions().mode() & 0o777), (32, 0o600));
        for create in [true, false] {
            assert_eq!(sealing_key(&dir, create).unwrap().open("p", "f", &sealed).unwrap(), "secret");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ash-{name}-{}", crate::config::new_id()));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_lost_key_is_never_replaced_silently_over_values_it_sealed() {
        let dir = scratch("orphan");
        let key_path = dir.join(SEALING_KEY);
        let key = sealing_key(&dir, true).unwrap();
        let id = key.id_hex();
        let sealed = key.seal("host", "discord_token", "token").unwrap();
        std::fs::write(dir.join("config.json"), format!("{{\"discord_token\":\"{sealed}\"}}")).unwrap();
        std::fs::remove_file(&key_path).unwrap();

        let refused = sealing_key(&dir, true).err().unwrap().to_string();
        assert!(refused.contains(&format!("key {id}.")), "{refused}");
        for part in [id.as_str(), "config.json", "secrets import-key", "secrets new-key"] {
            assert!(refused.contains(part), "{part}: {refused}");
        }
        assert!(!key_path.exists());
        assert_eq!(sealing_key(&dir, false).err().unwrap().kind(), std::io::ErrorKind::NotFound);

        // A copy in the settings history counts as much as the settings themselves, and a plain
        // value that merely starts like an envelope counts for nothing.
        std::fs::write(dir.join("config.json"), "{\"note\":\"!ark-hub-linux:v1:aes-256-gcm:legacy=value\"}").unwrap();
        let history = dir.join(crate::config::COPIES_FOLDER);
        std::fs::create_dir(&history).unwrap();
        std::fs::write(history.join("config-20261201-000000.json"), format!("[\"{sealed}\"]")).unwrap();
        assert!(sealing_key(&dir, true)
            .err()
            .unwrap()
            .to_string()
            .contains("config-20261201-000000.json"));
        assert!(!key_path.exists());

        // Only the operator's explicit word starts a new key, and it then serves new secrets.
        let (fresh, lost) = replace_lost_sealing_key(&dir).unwrap();
        assert_eq!(lost.as_deref(), Some(id.as_str()));
        assert_ne!(fresh, id);
        assert_eq!(sealing_key(&dir, true).unwrap().id_hex(), fresh);
        assert_eq!(
            replace_lost_sealing_key(&dir).err().unwrap().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert_eq!(sealing_key(&dir, false).unwrap().id_hex(), fresh);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_verified_recovery_copy_is_noted_kept_outside_and_brings_the_key_back() {
        let dir = scratch("recovery-state");
        let outside = scratch("recovery-copy");
        let copy = outside.join("sealing.key.wrapped");
        assert_eq!(recovery(&dir).unwrap(), Recovery::NoKey);
        assert!(recovery_advice(&dir).is_none());
        let key = sealing_key(&dir, true).unwrap();
        let id = key.id_hex();
        let sealed = key.seal("island", "rcon_password", "admin").unwrap();
        assert_eq!(recovery(&dir).unwrap(), Recovery::Unverified { key_id: id.clone() });
        let advice = recovery_advice(&dir).unwrap();
        assert!(
            advice.contains("secrets export-key") && advice.contains("whole state folder"),
            "{advice}"
        );

        let inside = export_sealing_key(&dir, &dir.join("copy"), b"passphrase").err().unwrap();
        assert_eq!(inside.kind(), std::io::ErrorKind::InvalidInput);
        assert!(!dir.join("copy").exists());
        assert_eq!(export_sealing_key(&dir, &copy, b"passphrase").unwrap(), id);
        assert!(matches!(recovery(&dir).unwrap(), Recovery::Verified { key_id, verified } if key_id == id && verified > 0));
        assert!(recovery_advice(&dir).is_none());
        let note = std::fs::metadata(dir.join(RECOVERY_NOTE)).unwrap();
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&note.permissions()) & 0o777, 0o600);

        // A new machine: the state folder came back without its key.
        std::fs::remove_file(dir.join(SEALING_KEY)).unwrap();
        std::fs::remove_file(dir.join(RECOVERY_NOTE)).unwrap();
        assert!(import_sealing_key(&dir, &copy, b"wrong").is_err());
        assert!(!dir.join(SEALING_KEY).exists());
        assert_eq!(import_sealing_key(&dir, &copy, b"passphrase").unwrap(), id);
        assert_eq!(
            sealing_key(&dir, false).unwrap().open("island", "rcon_password", &sealed).unwrap(),
            "admin"
        );
        assert!(matches!(recovery(&dir).unwrap(), Recovery::Verified { .. }));

        // A different key in place is never overwritten by an import.
        std::fs::remove_file(dir.join(SEALING_KEY)).unwrap();
        replace_lost_sealing_key(&dir).unwrap();
        assert_eq!(
            recovery(&dir).unwrap(),
            Recovery::Unverified {
                key_id: sealing_key(&dir, false).unwrap().id_hex()
            }
        );
        let other = import_sealing_key(&dir, &copy, b"passphrase").err().unwrap();
        assert_eq!(other.kind(), std::io::ErrorKind::AlreadyExists);
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(outside).unwrap();
    }
}
