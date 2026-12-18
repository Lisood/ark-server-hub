//! Mesa's software OpenGL. On a PC with no graphics card Windows draws the window on the CPU
//! (WARP), and Mesa does the same about ten times faster. Its two files are 77 MB,
//! so they aren't in the zip: the app downloads them the first time Windows would have to draw
//! the window itself, before the window opens if that is quick enough, otherwise behind it.
use crate::engine::lock;
use crate::hashing::{copy_hashed, sha256_of, CopyError};
use crate::paths::{is_reparse, wide, OPEN_REPARSE_POINT};
use std::ffi::c_void;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

mod shared;
pub use shared::*;

#[link(name = "kernel32")]
extern "system" {
    fn SetThreadErrorMode(mode: u32, before: *mut u32) -> i32;
    fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
}

/// One download: where from, and exactly what has to arrive.
struct Source<'a> {
    url: &'a str,
    size: u64,
    sha256: &'a str,
    /// The files kept from the archive's x64 folder, each with its size and SHA-256.
    files: &'a [(&'a str, u64, &'a str)],
}

const VERSION: &str = "26.2.6";
/// mesa-dist-win's own release, unchanged. The hashes were taken from that file on 2026-11-17.
const MESA: Source = Source {
    url: "https://github.com/pal1000/mesa-dist-win/releases/download/26.2.6/mesa3d-26.2.6-release-mingw.7z",
    size: DOWNLOAD_SIZE,
    sha256: "da0f71d9181b672c1918f3c342f11118c687f6059a46b16502845160733cc388",
    files: &[
        (
            "opengl32.dll",
            113_152,
            "281cf35807658dad1b9ec42f621b3b710a7d02da2057a6f8db3e5d0df333d788",
        ),
        (
            "libgallium_wgl.dll",
            77_694_464,
            "240a95c244906d19ada0b78fa949589e14417bcea2bfa8034be0320da323530c",
        ),
    ],
};
/// Each redraw is costly while Windows draws the window, so progress moves this often.
const PROGRESS_STEP: Duration = Duration::from_secs(2);

static STATE: Mutex<Fetch> = Mutex::new(Fetch::Idle);
static CORRUPT_CACHE: AtomicBool = AtomicBool::new(false);

pub fn state() -> Fetch {
    lock(&STATE).clone()
}

/// Where the downloaded copy is kept. The version is in the path, so a newer app fetches its own.
fn folder() -> PathBuf {
    crate::config::data_dir().join("mesa").join(VERSION)
}

/// A Mesa the app can load.
pub struct Found {
    pub dll: PathBuf,
    downloaded: bool,
}

/// True when Mesa's software OpenGL sits beside the exe, where Windows loads it from by itself. It
/// then replaces the real driver for this app, so that is only for a PC with no graphics card.
pub fn mesa_beside_exe() -> bool {
    std::env::current_exe().is_ok_and(|exe| exe.with_file_name("opengl32.dll").exists())
}

/// Mesa's opengl32.dll in a folder, if the library it needs is there too. Windows never loads it
/// from such a folder by itself, so a PC with a graphics card keeps its own driver.
fn mesa_in(folder: &Path) -> Option<PathBuf> {
    let dll = folder.join("opengl32.dll");
    (dll.is_file() && folder.join("libgallium_wgl.dll").is_file()).then_some(dll)
}

/// Loads Mesa's opengl32.dll before the window asks for OpenGL. The exe links opengl32.dll for
/// loading at first use (build.rs), and Windows then hands out the one already loaded.
fn load_mesa(dll: &Path) -> std::io::Result<()> {
    // Looks for libgallium_wgl.dll, which opengl32.dll needs, in the same folder.
    const ALTERED_SEARCH_PATH: u32 = 8;
    const FAIL_CRITICAL_ERRORS: u32 = 1;
    let name = wide(&dll.to_string_lossy());
    let mut before = 0;
    // SAFETY: the name is a live, null-terminated string, and `before` is a live local. The
    // library stays loaded on purpose.
    unsafe {
        // Otherwise a damaged file stops the app at a Windows message box until someone presses OK.
        SetThreadErrorMode(FAIL_CRITICAL_ERRORS, &mut before);
        let library = LoadLibraryExW(name.as_ptr(), null_mut(), ALTERED_SEARCH_PATH);
        let error = std::io::Error::last_os_error();
        SetThreadErrorMode(before, null_mut());
        if library.is_null() {
            Err(error)
        } else {
            Ok(())
        }
    }
}

/// The `mesa` folder beside the exe first, which someone put there by hand, then the downloaded copy.
pub fn found() -> Option<Found> {
    let beside = std::env::current_exe().ok().and_then(|exe| mesa_in(&exe.with_file_name("mesa")));
    beside.map(|dll| Found { dll, downloaded: false }).or_else(|| {
        (!CORRUPT_CACHE.load(Ordering::Relaxed))
            .then(|| mesa_in(&folder()))
            .flatten()
            .map(|dll| Found { dll, downloaded: true })
    })
}

const BACKUP_SEMANTICS: u32 = 0x0200_0000;
const SHARE_READ: u32 = 1;
const SHARE_WRITE: u32 = 2;
const LIST_DIRECTORY: u32 = 1;

/// Checks the application-owned components without following reparse points. The resolved
/// parent may be a redirected Windows profile folder, but the app's own directories may not.
/// Deny delete sharing on every component so none can be renamed or replaced while held.
/// Write sharing is left on: Windows opens a directory for FILE_ADD_FILE when renaming a file into it,
/// as publishing a staged DLL does, and as anything else saved in the app's data folder does meanwhile.
fn cache_directory(root: &Path, target: &Path, create: bool) -> io::Result<(PathBuf, Vec<File>)> {
    let root = std::path::absolute(root)?;
    let target = std::path::absolute(target)?;
    let rest = target.strip_prefix(&root).map_err(io::Error::other)?;
    let parent = root.parent().ok_or_else(|| io::Error::other("No Mesa cache parent"))?;
    if create {
        std::fs::create_dir_all(parent)?;
    }
    let mut path = parent
        .canonicalize()?
        .join(root.file_name().ok_or_else(|| io::Error::other("No Mesa cache root"))?);
    let mut held = Vec::new();
    let mut check = |path: &Path| -> io::Result<()> {
        if create {
            match std::fs::create_dir(path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        let file = std::fs::OpenOptions::new()
            .access_mode(LIST_DIRECTORY)
            .share_mode(SHARE_READ | SHARE_WRITE)
            .custom_flags(OPEN_REPARSE_POINT | BACKUP_SEMANTICS)
            .open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_dir() || is_reparse(&metadata) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{} is not an ordinary cache directory", path.display()),
            ));
        }
        held.push(file);
        Ok(())
    };
    check(&path)?;
    for component in rest.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(io::Error::other("Invalid Mesa cache directory"));
        };
        path.push(name);
        check(&path)?;
    }
    Ok((path, held))
}

/// Loads Mesa before the window asks for OpenGL. The downloaded copy sits where any program of
/// this user can write, and this app often runs as administrator, so that copy is loaded only
/// while it is still byte for byte what was downloaded. Its files are then kept open for as long
/// as the app runs, so nothing can swap them afterwards.
pub fn load(found: &Found) -> Result<(), String> {
    if !found.downloaded {
        return load_mesa(&found.dll).map_err(|error| error.to_string());
    }
    // A cache access failure is shown as a failed fetch so the window can explain the slowdown and offer another try.
    let refused = |error: String| {
        *lock(&STATE) = Fetch::Failed(error.clone());
        error
    };
    let root = crate::config::data_dir();
    let (folder, _directories) = cache_directory(&root, &root.join("mesa").join(VERSION), false).map_err(|e| refused(e.to_string()))?;
    let held = verified(&folder, MESA.files).map_err(|error| {
        // A sharing/read failure is not proof of corrupt data. Never delete here: even a
        // confirmed mismatch can be replaced by a verified download without removing a tree.
        if error.mismatched {
            CORRUPT_CACHE.store(true, Ordering::Relaxed);
            return error.to_string();
        }
        refused(error.to_string())
    })?;
    load_mesa(&folder.join("opengl32.dll")).map_err(|error| error.to_string())?;
    std::mem::forget(held);
    Ok(())
}

/// Opens each file so that nothing can write to it or replace it while it stays open, and checks
/// that it is the file that was downloaded.
fn verified(folder: &Path, files: &[(&str, u64, &str)]) -> Result<Vec<File>, VerificationError> {
    files
        .iter()
        .map(|(name, size, sha256)| {
            let access = |message, error| VerificationError {
                message: format!("{name} {message} ({error})"),
                mismatched: false,
            };
            let mismatch = || VerificationError {
                message: format!("{name} isn't the file that was downloaded"),
                mismatched: true,
            };
            let mut file = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(SHARE_READ)
                .custom_flags(OPEN_REPARSE_POINT)
                .open(folder.join(name))
                .map_err(|error| access("couldn't be opened", error))?;
            let metadata = file.metadata().map_err(|error| access("couldn't be checked", error))?;
            if !metadata.is_file() || is_reparse(&metadata) {
                return Err(VerificationError {
                    message: format!("{name} is not an ordinary cache file"),
                    mismatched: false,
                });
            }
            if metadata.len() != *size {
                return Err(mismatch());
            }
            let (found, length) = sha256_of(&mut file).map_err(|error| access("couldn't be read", error))?;
            if length != *size || found != *sha256 {
                return Err(mismatch());
            }
            Ok(file)
        })
        .collect()
}

#[derive(Debug)]
struct VerificationError {
    message: String,
    mismatched: bool,
}

impl std::fmt::Display for VerificationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Saves the download to `to`. Anything but the exact file the app expects is an error: a page
/// from a login wall or a proxy, a download cut short, or a file someone has changed.
fn download(source: &Source, agent: &ureq::Agent, to: &Path, report: &dyn Fn(Fetch)) -> Result<(), String> {
    let mut response = agent.get(source.url).call().map_err(|error| crate::net::plain_error(&error))?;
    // The limit stops a wrong, endless answer from filling the drive. It is one byte past the
    // file, as ureq counts reaching its limit as an error even when the answer ends there.
    let mut body = response.body_mut().with_config().limit(source.size + 1).reader();
    let mut file = fresh(to).map_err(|error| format!("it couldn't be saved ({error})"))?;
    let mut told = Instant::now();
    let (hash, done) = copy_hashed(&mut body, &mut file, source.size, |done| {
        if told.elapsed() >= PROGRESS_STEP {
            told = Instant::now();
            report(Fetch::Downloading(done));
        }
    })
    .map_err(|error| match error {
        CopyError::Read(error, done) => format!("the download stopped after {} ({error})", crate::process::format_bytes(done)),
        CopyError::Write(error) => format!("it couldn't be saved ({error})"),
    })?;
    if done > source.size {
        return Err("the download is bigger than the file this version of the app expects, so it wasn't used".to_string());
    }
    file.flush().map_err(|error| format!("it couldn't be saved ({error})"))?;
    if done != source.size {
        return Err(format!(
            "the download stopped early, at {} of {}",
            crate::process::format_bytes(done),
            crate::process::format_bytes(source.size)
        ));
    }
    if hash != source.sha256 {
        return Err("the download isn't the file this version of the app expects, so it wasn't used".to_string());
    }
    Ok(())
}

/// Writes one file from the archive beside its final name, and checks it before it can be used.
fn save(data: &mut dyn Read, name: &str, to: &Path, size: u64, sha256: &str) -> Result<(), String> {
    let mut file = fresh(to).map_err(|error| format!("{name} couldn't be saved ({error})"))?;
    let (hash, done) = copy_hashed(data, &mut file, size, |_| {}).map_err(|error| match error {
        CopyError::Read(error, _) => format!("{name} couldn't be unpacked ({error})"),
        CopyError::Write(error) => format!("{name} couldn't be saved ({error})"),
    })?;
    file.flush().map_err(|error| format!("{name} couldn't be saved ({error})"))?;
    if done != size || hash != sha256 {
        return Err(format!("{name} in the download isn't the file this version of the app expects"));
    }
    Ok(())
}

/// Takes the wanted files out of the archive's x64 folder. Each is written under another name,
/// and all are named properly only once every one of them has passed its check, so a half
/// unpacked Mesa is never found.
fn unpack(archive: &Path, folder: &Path, files: &[(&str, u64, &str)]) -> Result<(), String> {
    let part = |name: &str| folder.join(format!("{name}.part"));
    let mut reader = sevenz_rust2::ArchiveReader::open(archive, sevenz_rust2::Password::empty())
        .map_err(|error| format!("the download couldn't be opened ({error})"))?;
    // Measured on the real archive: one thread needs 470 MB while it unpacks, the default 1 GB.
    reader.set_thread_count(1);
    let mut left = files.len();
    let mut failure = None;
    reader
        .for_each_entries(|entry, data| {
            let Some((name, size, sha256)) = files.iter().find(|(name, ..)| entry.name() == format!("x64/{name}")) else {
                return Ok(true);
            };
            match save(data, name, &part(name), *size, sha256) {
                Ok(()) => left -= 1,
                Err(error) => {
                    failure = Some(error);
                    return Ok(false);
                }
            }
            Ok(left > 0)
        })
        .map_err(|error| format!("the download couldn't be unpacked ({error})"))?;
    if let Some(error) = failure {
        return Err(error);
    }
    if left > 0 {
        return Err("the download has no 64-bit Mesa in it".to_string());
    }
    publish(folder, files)
}

/// Names each checked `.part` file properly, then checks them all again under their names. The check
/// when it was written closed with the file, and the rename moves whatever is under the staging name
/// by then, so only the files as published are trusted. A copy already there is set aside first. If
/// anything fails, only what this attempt put in place comes out, what it set aside goes back, and
/// whatever of that couldn't be done is said.
fn publish(folder: &Path, files: &[(&str, u64, &str)]) -> Result<(), String> {
    // Every staged file is checked before any is named, so none goes in place unchecked.
    let parts: Vec<(String, u64, &str)> = files
        .iter()
        .map(|(name, size, sha256)| (format!("{name}.part"), *size, *sha256))
        .collect();
    let parts: Vec<(&str, u64, &str)> = parts.iter().map(|(name, size, sha256)| (name.as_str(), *size, *sha256)).collect();
    drop(verified(folder, &parts).map_err(|e| e.to_string())?);
    // Each copy already there is set aside, not overwritten, so a failure can put it back.
    let (mut placed, mut aside) = (Vec::new(), Vec::new());
    let mut failure = None;
    for (name, ..) in files {
        let (part, file, old) = (
            folder.join(format!("{name}.part")),
            folder.join(name),
            folder.join(format!("{name}.old")),
        );
        if std::fs::symlink_metadata(&file).is_ok() {
            let _ = std::fs::remove_file(&old);
            if let Err(error) = std::fs::rename(&file, &old) {
                failure = Some(format!(
                    "{name} couldn't be put in place, as the copy already there couldn't be set aside ({error})"
                ));
                break;
            }
            aside.push((file.clone(), old));
        }
        if let Err(error) = std::fs::rename(&part, &file) {
            failure = Some(format!("{name} couldn't be put in place ({error})"));
            break;
        }
        placed.push(file);
    }
    let failure = failure.or_else(|| {
        verified(folder, files)
            .err()
            .map(|error| format!("{error}, as it was changed while it was put in place"))
    });
    let Some(error) = failure else {
        for (_, old) in &aside {
            let _ = std::fs::remove_file(old);
        }
        return Ok(());
    };
    // Only what this attempt put in place comes out, and what it set aside goes back.
    let mut undo_errors = Vec::new();
    for file in &placed {
        if let Err(problem) = std::fs::remove_file(file) {
            undo_errors.push(format!("{} couldn't be removed ({problem})", file.display()));
        }
    }
    for (file, old) in &aside {
        if let Err(problem) = std::fs::rename(old, file) {
            undo_errors.push(format!("{} couldn't be put back ({problem})", file.display()));
        }
    }
    if undo_errors.is_empty() {
        Err(error)
    } else {
        Err(format!("{error}. Undoing it failed too: {}", undo_errors.join("; ")))
    }
}

/// A new file at `path`, never one already there. The cache is where any program of this user can
/// write, so a file left under a staging name could be a link to another file, which opening it
/// for writing would follow and overwrite, as this app often runs as administrator. A link that
/// turns up again before the file is made stops the open rather than taking the write.
fn fresh(path: &Path) -> std::io::Result<File> {
    let _ = std::fs::remove_file(path);
    std::fs::OpenOptions::new().write(true).create_new(true).open(path)
}

/// Downloads and unpacks into `folder`, leaving nothing half done behind when it fails. The folder
/// must be in `root` on disk, not led out of it by a junction on the way.
fn fetch(source: &Source, agent: &ureq::Agent, root: &Path, folder: &Path, report: &dyn Fn(Fetch)) -> Result<(), String> {
    let (folder, _directories) =
        cache_directory(root, folder, true).map_err(|error| format!("{} can't be used ({error})", folder.display()))?;
    let archive = folder.join("mesa.7z.part");
    let result = download(source, agent, &archive, report).and_then(|()| {
        report(Fetch::Unpacking);
        unpack(&archive, &folder, source.files)
    });
    let _ = std::fs::remove_file(&archive);
    for (name, ..) in source.files {
        let _ = std::fs::remove_file(folder.join(format!("{name}.part")));
    }
    // The reason is shown inside a sentence, so it loses the library's label and its own full stop.
    result.map_err(|error| error.trim_start_matches("io: ").trim_end_matches('.').to_string())
}

/// Removes the copies earlier versions of this app fetched: the folders beside this one named like a
/// version, and never through a link.
fn remove_old_versions(root: &Path) {
    let Ok((mesa, _held)) = cache_directory(root, &root.join("mesa"), false) else {
        return;
    };
    let version = |name: &str| {
        name.contains('.')
            && name
                .split('.')
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    };
    for entry in std::fs::read_dir(mesa).into_iter().flatten().flatten() {
        let old = entry.file_name().to_str().is_some_and(|name| name != VERSION && version(name));
        if old && entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Fetches Mesa and waits for it, for when no window can open to show progress.
pub fn fetch_now() -> Result<(), String> {
    let result = fetch(&MESA, crate::net::download(), &crate::config::data_dir(), &folder(), &|_| {});
    log_result(&result);
    result
}

fn log_result(result: &Result<(), String>) {
    match result {
        Ok(()) => {
            CORRUPT_CACHE.store(false, Ordering::Relaxed);
            remove_old_versions(&crate::config::data_dir());
            crate::engine::write_app_log("app", &format!("Mesa {VERSION} is downloaded to {}.", folder().display()));
        }
        Err(error) => crate::engine::write_app_log(
            "app",
            &format!("Mesa couldn't be downloaded: {error}. The app tries again the next time it opens."),
        ),
    }
}

/// Starts fetching Mesa in the background, unless that is under way or done. `changed` is called
/// whenever `state` has something new to show.
pub fn fetch_in_background(changed: fn()) {
    {
        let mut state = lock(&STATE);
        if matches!(*state, Fetch::Downloading(_) | Fetch::Unpacking | Fetch::Ready) {
            return;
        }
        *state = Fetch::Downloading(0);
    }
    let report = move |state: Fetch| {
        *lock(&STATE) = state;
        changed();
    };
    let started = std::thread::Builder::new().name("mesa".into()).spawn(move || {
        crate::engine::write_app_log(
            "app",
            &format!(
                "This PC has no graphics card for the window, so Mesa {VERSION} is being downloaded to draw it ({}).",
                crate::process::format_bytes(MESA.size)
            ),
        );
        let result = fetch(&MESA, crate::net::download(), &crate::config::data_dir(), &folder(), &report);
        log_result(&result);
        report(result.map_or_else(Fetch::Failed, |()| Fetch::Ready));
    });
    if let Err(error) = started {
        report(Fetch::Failed(error.to_string()));
    }
}

/// Whether a fetch has ended, well or not.
fn settled(fetch: &Fetch) -> bool {
    matches!(fetch, Fetch::Ready | Fetch::Failed(_))
}

/// Starts fetching Mesa in the background, unless that is under way or done, and waits until it
/// has settled or `limit` runs out (`None` waits for as long as it takes). A fetch still going
/// when the limit runs out carries on behind the window. Returns how far it had got.
pub fn fetch_and_wait(changed: fn(), limit: Option<Duration>) -> Fetch {
    fetch_in_background(changed);
    let started = Instant::now();
    loop {
        let fetch = state();
        if settled(&fetch) || limit.is_some_and(|limit| started.elapsed() >= limit) {
            return fetch;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::scratch;
    use std::net::TcpListener;

    /// A small archive laid out as mesa-dist-win's: the two files in x64, another opengl32.dll in
    /// x86 and a readme.
    const ARCHIVE: &[u8] = include_bytes!("../assets/mesa-test.7z");
    const OPENGL: &[u8] = b"fixture opengl32";
    const GALLIUM: &[u8] = b"fixture libgallium";

    #[test]
    fn the_zips_mesa_needs_both_files_and_a_real_library() {
        let folder = scratch("mesa-library");
        assert_eq!(mesa_in(&folder), None);
        std::fs::write(folder.join("opengl32.dll"), "not a library").unwrap();
        assert_eq!(mesa_in(&folder), None);
        std::fs::write(folder.join("libgallium_wgl.dll"), "not a library").unwrap();
        let dll = mesa_in(&folder).unwrap();
        assert_eq!(dll, folder.join("opengl32.dll"));
        // A damaged file is refused, so the app goes on without Mesa.
        assert!(load_mesa(&dll).is_err());
        std::fs::remove_dir_all(&folder).unwrap();
    }

    fn sha256(mut bytes: &[u8]) -> String {
        sha256_of(&mut bytes).unwrap().0
    }

    fn agent() -> ureq::Agent {
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(10)))
            .build()
            .into()
    }

    /// Answers one request with `head` and `body`, then closes.
    fn serve(head: String, body: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 2048];
            let _ = stream.read(&mut request);
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
        });
        format!("http://{address}/mesa.7z")
    }

    fn ok(body: &[u8]) -> String {
        serve(
            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()),
            body.to_vec(),
        )
    }

    /// Fetches the test archive from `url` as if it were the real one, and says what is left in the folder.
    fn fetch_fixture(name: &str, url: &str, size: u64, sha256: &str, files: &[(&str, u64, &str)]) -> (Result<(), String>, Vec<String>) {
        let root = scratch(name);
        let folder = root.join("mesa").join(VERSION);
        let result = fetch(&Source { url, size, sha256, files }, &agent(), &root, &folder, &|_| {});
        let mut left: Vec<String> = std::fs::read_dir(&folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        if result.is_ok() {
            assert_eq!(std::fs::read(folder.join("opengl32.dll")).unwrap(), OPENGL);
            assert_eq!(std::fs::read(folder.join("libgallium_wgl.dll")).unwrap(), GALLIUM);
        }
        std::fs::remove_dir_all(root).unwrap();
        (result, left)
    }

    #[test]
    fn a_fetch_has_settled_only_once_it_is_ready_or_failed() {
        assert!(!settled(&Fetch::Idle));
        assert!(!settled(&Fetch::Downloading(5)));
        assert!(!settled(&Fetch::Unpacking));
        assert!(settled(&Fetch::Ready));
        assert!(settled(&Fetch::Failed("offline".to_string())));
    }

    #[test]
    fn a_hash_is_the_well_known_one() {
        assert_eq!(sha256(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(sha256_of(&mut &b"abc"[..]).unwrap().1, 3);
    }

    #[test]
    fn the_pinned_download_is_well_formed() {
        assert!(MESA.url.starts_with("https://") && MESA.url.contains(VERSION) && DOWNLOAD_PAGE.contains(VERSION));
        for hash in [MESA.sha256].into_iter().chain(MESA.files.iter().map(|(_, _, hash)| *hash)) {
            assert!(
                hash.len() == 64 && hash.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')),
                "{hash}"
            );
        }
        // The two names are the ones the app looks for before it loads Mesa.
        assert_eq!(
            MESA.files.iter().map(|(name, ..)| *name).collect::<Vec<_>>(),
            ["opengl32.dll", "libgallium_wgl.dll"]
        );
    }

    #[test]
    fn a_good_download_leaves_only_the_two_checked_files() {
        let files = [
            ("opengl32.dll", OPENGL.len() as u64, sha256(OPENGL)),
            ("libgallium_wgl.dll", GALLIUM.len() as u64, sha256(GALLIUM)),
        ];
        let files: Vec<(&str, u64, &str)> = files.iter().map(|(name, size, hash)| (*name, *size, hash.as_str())).collect();
        let (result, left) = fetch_fixture("good", &ok(ARCHIVE), ARCHIVE.len() as u64, &sha256(ARCHIVE), &files);
        assert_eq!(result, Ok(()));
        // The x86 opengl32.dll, the readme, the archive and the part files are all gone.
        assert_eq!(left, ["libgallium_wgl.dll", "opengl32.dll"]);
    }

    #[test]
    fn a_held_fetch_directory_allows_child_renames_but_cannot_be_renamed() {
        let root = scratch("fetch-sharing");
        let folder = root.join(VERSION);
        let (path, held) = cache_directory(&folder, &folder, true).unwrap();
        std::fs::write(path.join("test.part"), "fixture").unwrap();
        std::fs::rename(path.join("test.part"), path.join("test.dll")).unwrap();
        // The parent isn't held: this failure must come from the sharing on the directory itself.
        let renamed = root.join("renamed");
        assert!(std::fs::rename(&folder, &renamed).is_err());
        drop(held);
        std::fs::rename(&folder, &renamed).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn files_can_be_saved_in_the_data_folder_while_mesa_downloads() {
        let root = scratch("data-folder");
        let target = root.join("mesa").join(VERSION);
        let held = cache_directory(&root, &target, true).unwrap();
        crate::config::atomic_write(&root.join("status_board.json"), b"1").unwrap();
        assert!(
            std::fs::rename(root.join("mesa"), root.join("moved")).is_err(),
            "still held in place"
        );
        drop(held);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_the_version_in_use_is_kept() {
        let root = scratch("old-versions");
        let mesa = root.join("mesa");
        for folder in ["26.1.0", "25.0.7", VERSION, "mine"] {
            std::fs::create_dir_all(mesa.join(folder)).unwrap();
            std::fs::write(mesa.join(folder).join("opengl32.dll"), "x").unwrap();
        }
        let outside = scratch("old-outside");
        std::fs::write(outside.join("keep.txt"), "keep").unwrap();
        let linked = crate::paths::junction(&mesa.join("24.0.0"), &outside);
        remove_old_versions(&root);
        assert!(!mesa.join("26.1.0").exists() && !mesa.join("25.0.7").exists());
        assert!(mesa.join(VERSION).is_dir() && mesa.join("mine").is_dir());
        assert!(outside.join("keep.txt").is_file());
        if linked {
            let _ = std::fs::remove_dir(mesa.join("24.0.0"));
        }
        std::fs::remove_dir_all(root).unwrap();
        std::fs::remove_dir_all(outside).unwrap();
    }

    #[test]
    fn a_link_left_under_a_staging_name_is_never_written_through() {
        let files = [
            ("opengl32.dll", OPENGL.len() as u64, sha256(OPENGL)),
            ("libgallium_wgl.dll", GALLIUM.len() as u64, sha256(GALLIUM)),
        ];
        let files: Vec<(&str, u64, &str)> = files.iter().map(|(name, size, hash)| (*name, *size, hash.as_str())).collect();
        let (outside, folder) = (scratch("staging-victim"), scratch("staging"));
        // Hard links need no special rights, and opening one for writing writes the other file.
        for name in ["mesa.7z.part", "opengl32.dll.part"] {
            std::fs::write(outside.join(name), "someone else's file").unwrap();
            std::fs::hard_link(outside.join(name), folder.join(name)).unwrap();
        }
        let source = Source {
            url: &ok(ARCHIVE),
            size: ARCHIVE.len() as u64,
            sha256: &sha256(ARCHIVE),
            files: &files,
        };
        assert_eq!(fetch(&source, &agent(), &folder, &folder, &|_| {}), Ok(()));
        for name in ["mesa.7z.part", "opengl32.dll.part"] {
            assert_eq!(
                std::fs::read_to_string(outside.join(name)).unwrap(),
                "someone else's file",
                "{name}"
            );
        }
        assert_eq!(std::fs::read(folder.join("opengl32.dll")).unwrap(), OPENGL);
        // A folder led out of its root by a junction is refused before anything is written.
        let root = scratch("staging-root");
        if crate::paths::junction(&root.join("mesa"), &outside) {
            let led = root.join("mesa").join("26.0");
            assert!(fetch(&source, &agent(), &root, &led, &|_| {}).is_err());
            assert!(!outside.join("26.0").exists());
        }
        for folder in [root, folder, outside] {
            let _ = std::fs::remove_dir_all(folder);
        }
    }

    #[test]
    fn a_file_swapped_in_after_its_check_is_never_published_and_a_failure_restores_the_old_copy() {
        let folder = scratch("publish");
        let (opengl, gallium) = (sha256(OPENGL), sha256(GALLIUM));
        let files = [
            ("opengl32.dll", OPENGL.len() as u64, opengl.as_str()),
            ("libgallium_wgl.dll", GALLIUM.len() as u64, gallium.as_str()),
        ];
        std::fs::write(folder.join("opengl32.dll.part"), OPENGL).unwrap();
        // Checked when written, then replaced under the staging name before the rename.
        std::fs::write(folder.join("libgallium_wgl.dll.part"), b"fixture libgalliuM").unwrap();
        assert!(publish(&folder, &files)
            .unwrap_err()
            .contains("libgallium_wgl.dll.part isn't the file"));
        assert!(
            !folder.join("opengl32.dll").exists() && !folder.join("libgallium_wgl.dll").exists(),
            "nothing goes in place before every file is checked"
        );
        // A rename that fails part way takes back only the ones this attempt put in place.
        std::fs::write(folder.join("libgallium_wgl.dll.part"), GALLIUM).unwrap();
        std::fs::create_dir_all(folder.join("libgallium_wgl.dll").join("in-the-way")).unwrap();
        std::fs::write(folder.join("opengl32.dll.part"), OPENGL).unwrap();
        std::fs::create_dir_all(folder.join("libgallium_wgl.dll.old").join("in-the-way")).unwrap();
        assert!(publish(&folder, &files).unwrap_err().contains("couldn't be put in place"));
        assert!(
            !folder.join("opengl32.dll").exists(),
            "the first file isn't left in place unchecked"
        );
        assert!(
            folder.join("libgallium_wgl.dll").join("in-the-way").is_dir(),
            "what this attempt never replaced stays"
        );
        for name in ["libgallium_wgl.dll", "libgallium_wgl.dll.old"] {
            std::fs::remove_dir_all(folder.join(name)).unwrap();
        }
        std::fs::write(folder.join("opengl32.dll.part"), OPENGL).unwrap();
        std::fs::write(folder.join("libgallium_wgl.dll.part"), GALLIUM).unwrap();
        assert_eq!(publish(&folder, &files), Ok(()));
        assert!(
            !folder.join("opengl32.dll.old").exists(),
            "nothing set aside is left once it worked"
        );
        // A failure puts back the copy that was there before, rather than leaving none.
        std::fs::write(folder.join("opengl32.dll.part"), OPENGL).unwrap();
        std::fs::write(folder.join("libgallium_wgl.dll.part"), GALLIUM).unwrap();
        std::fs::create_dir_all(folder.join("libgallium_wgl.dll.old").join("in-the-way")).unwrap();
        assert!(publish(&folder, &files).is_err());
        assert_eq!(
            std::fs::read(folder.join("opengl32.dll")).unwrap(),
            OPENGL,
            "the earlier copy is back"
        );
        assert_eq!(
            std::fs::read(folder.join("libgallium_wgl.dll")).unwrap(),
            GALLIUM,
            "and the one never touched stays"
        );
        assert!(verified(&folder, &files).is_ok());
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn a_wrong_or_broken_download_is_refused_and_leaves_nothing() {
        let hash = sha256(ARCHIVE);
        let size = ARCHIVE.len() as u64;
        let opengl = sha256(OPENGL);
        let gallium = sha256(GALLIUM);
        let files = [
            ("opengl32.dll", OPENGL.len() as u64, opengl.as_str()),
            ("libgallium_wgl.dll", GALLIUM.len() as u64, gallium.as_str()),
        ];
        let refused = |name: &str, url: &str, size: u64, hash: &str, files: &[(&str, u64, &str)], expected: &str| {
            let (result, left) = fetch_fixture(name, url, size, hash, files);
            let error = result.expect_err(name);
            assert!(error.contains(expected), "{name}: {error}");
            assert!(left.is_empty(), "{name} left {left:?}");
        };
        // Another file of the same size, as a changed download would be.
        let mut changed = ARCHIVE.to_vec();
        changed[40] ^= 1;
        refused("changed", &ok(&changed), size, &hash, &files, "isn't the file this version");
        // A sign-in or error page in place of the file.
        refused(
            "page",
            &ok(b"<html>Sign in to continue</html>"),
            size,
            &hash,
            &files,
            "stopped early",
        );
        // The connection drops part way.
        let cut = serve(
            format!("HTTP/1.1 200 OK\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n"),
            ARCHIVE[..100].to_vec(),
        );
        refused("cut", &cut, size, &hash, &files, "stopped");
        // More than the file should be, which must not fill the drive.
        let mut long = ARCHIVE.to_vec();
        long.extend([0; 4096]);
        refused("long", &ok(&long), size, &hash, &files, "bigger than the file");
        let mut one_more = ARCHIVE.to_vec();
        one_more.push(0);
        refused("one-more", &ok(&one_more), size, &hash, &files, "bigger than the file");
        // The site says no.
        refused(
            "missing",
            &serve(
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                Vec::new(),
            ),
            size,
            &hash,
            &files,
            "status 404",
        );
        // Nothing is listening: no network, or a firewall.
        let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let (result, left) = fetch_fixture("offline", &format!("http://{closed}/mesa.7z"), size, &hash, &files);
        assert!(result.is_err() && left.is_empty(), "{result:?} {left:?}");
        let error = result.unwrap_err();
        assert!(!error.starts_with("io:") && !error.ends_with('.'), "{error}");
        // The right archive, but a file inside isn't the one expected.
        let other = sha256(b"something else");
        let wrong = [("opengl32.dll", OPENGL.len() as u64, other.as_str()), files[1]];
        refused("inside", &ok(ARCHIVE), size, &hash, &wrong, "opengl32.dll in the download isn't");
        // The right archive, with a wanted file missing from it.
        let absent = [files[0], ("vulkan.dll", 4, other.as_str())];
        refused("absent", &ok(ARCHIVE), size, &hash, &absent, "no 64-bit Mesa");
    }

    #[test]
    fn a_downloaded_copy_that_was_changed_is_not_loaded() {
        let folder = scratch("verify");
        let (opengl, gallium) = (sha256(OPENGL), sha256(GALLIUM));
        let files = [
            ("opengl32.dll", OPENGL.len() as u64, opengl.as_str()),
            ("libgallium_wgl.dll", GALLIUM.len() as u64, gallium.as_str()),
        ];
        let missing = verified(&folder, &files).unwrap_err();
        assert!(missing.to_string().contains("couldn't be opened") && !missing.mismatched);
        std::fs::write(folder.join("unrelated.txt"), "keep").unwrap();
        std::fs::write(folder.join("opengl32.dll"), OPENGL).unwrap();
        std::fs::write(folder.join("libgallium_wgl.dll"), GALLIUM).unwrap();
        let held = verified(&folder, &files).unwrap();
        // While the app holds them, nothing can change or replace them.
        assert!(std::fs::write(folder.join("opengl32.dll"), b"swapped").is_err());
        assert!(std::fs::remove_file(folder.join("libgallium_wgl.dll")).is_err());
        drop(held);
        // The same size with other bytes, then another size.
        std::fs::write(folder.join("libgallium_wgl.dll"), b"fixture libgalliuM").unwrap();
        assert!(verified(&folder, &files).unwrap_err().mismatched);
        std::fs::write(folder.join("libgallium_wgl.dll"), GALLIUM).unwrap();
        std::fs::write(folder.join("opengl32.dll"), b"longer than it was before").unwrap();
        assert!(verified(&folder, &files).unwrap_err().mismatched);
        assert_eq!(std::fs::read_to_string(folder.join("unrelated.txt")).unwrap(), "keep");
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn a_redirected_cache_is_not_opened_or_cleaned() {
        let root = scratch("n03-root");
        let outside = scratch("n03-outside");
        let target = root.join("mesa").join(VERSION);
        let external = outside.join(VERSION);
        std::fs::create_dir(&external).unwrap();
        let unrelated = external.join("keep.txt");
        std::fs::write(&unrelated, "keep").unwrap();
        let link = root.join("mesa");
        assert!(crate::paths::junction(&link, &outside), "a disposable junction");
        assert!(cache_directory(&root, &target, false).is_err());
        assert!(cache_directory(&root, &target, true).is_err());
        assert_eq!(std::fs::read_to_string(unrelated).unwrap(), "keep");
        std::fs::remove_dir(link).unwrap();
        std::fs::remove_dir_all(root).unwrap();
        std::fs::remove_dir_all(outside).unwrap();
    }

    #[test]
    #[ignore = "downloads the real 53 MB Mesa from GitHub"]
    fn the_real_mesa_downloads_and_passes_every_check() {
        let folder = scratch("real");
        assert_eq!(fetch(&MESA, crate::net::download(), &folder, &folder, &|_| {}), Ok(()));
        let held = verified(&folder, MESA.files).unwrap();
        drop(held);
        assert!(mesa_in(&folder).is_some());
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
