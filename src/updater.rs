//! The updater, and what the app reads at start-up of what it left.
//!
//! The running app never replaces its own files. It downloads, checks and unpacks an update into the staging folder
//! beside the program (`selfupdate`), copies the new program there as `updater.exe`, and on "Restart now" starts it
//! with `--apply-update` and closes. The updater waits for the app to end, backs the six shipped files up into the
//! staging folder, renames each new one over the old one (an atomic replace, so no name is ever missing), the program
//! last, and opens the app again. Anything that fails puts the backed-up set back. Whatever point it is stopped at,
//! the next start of the app finds a whole old or a whole new set (`settle`).

use crate::paths::while_held;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Beside the program, on the same drive, so a new file is renamed over the old one.
pub(crate) const STAGING: &str = "ark-server-hub-update";
/// In the staging folder: the six new files, checked and unpacked by the app.
pub(crate) const NEW: &str = "new";
/// In the staging folder: the old six, copied there before anything is replaced. It appears whole or not at all.
const OLD: &str = "old";
/// Where the backups are copied before they become `old`. Never read: removed with the staging folder.
const OLD_PART: &str = "old.part";
/// Where `old` goes once the update is known to be in. Never read: removed with the staging folder.
const OLD_DONE: &str = "old.done";
/// In the staging folder: a copy of the new program, run as the updater.
pub(crate) const UPDATER: &str = "updater.exe";
/// Held while downloading, waiting for restart, applying an update or recovering one.
const LOCK: &str = "updater.lock";
/// In the staging folder: one line saying why the update wasn't installed.
const FAILED: &str = "failed.txt";
/// While this marker exists, even a complete swap must be rolled back on recovery.
const VERIFYING: &str = "verifying";
/// Temporary name for a running Windows executable moved aside during rollback, removed on the next start.
const REPLACED_PROGRAM: &str = "ark-server-hub.exe.replaced";
pub(crate) const PROGRAM: &str = "ark-server-hub.exe";
pub(crate) const CLI: &str = "arkhub.exe";
pub(crate) const MANIFEST: &str = "MANIFEST.json";
/// Exactly what the Windows zip holds (tools/package.py, `write_program_zip`).
pub(crate) const DOCUMENTS: [&str; 3] = ["README.md", "LICENSE", "THIRD-PARTY-NOTICES.txt"];
pub(crate) const SHIPPED: [&str; 6] = [PROGRAM, CLI, MANIFEST, DOCUMENTS[0], DOCUMENTS[1], DOCUMENTS[2]];
/// The program goes in last, so the update counts as installed only once every other file is in.
const ORDER: [&str; 6] = [CLI, MANIFEST, "README.md", "LICENSE", "THIRD-PARTY-NOTICES.txt", PROGRAM];
pub(crate) const APPLY_ARG: &str = "--apply-update";
pub(crate) const MANIFEST_ARG: &str = "--manifest-sha256";
pub(crate) const DOCUMENTS_ARG: &str = "--documents-sha256";
/// How long the updater waits for the app to close: far above what a close takes (`host_runtime::CLOSE_WRITE` and
/// the bot's goodbye), so it never gives up on a close that is going normally.
const EXIT_WAIT: Duration = Duration::from_secs(180);
/// How long the updater waits for a file another program holds. Windows can keep the old program for a moment after it
/// closed, and a virus scanner may read any of them.
const HELD_WAIT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 10 });
/// What a file someone else holds open says when it is to be replaced.
const IN_USE: &str = "is in use. Close any arkhub command or MCP session";

/// What `--apply-update` is given: the old app's process and what the app is opened with again.
#[derive(Debug, PartialEq)]
pub(crate) struct Apply {
    pub(crate) pid: u32,
    pub(crate) manifest_sha256: String,
    pub(crate) documents: Option<[String; 3]>,
    pub(crate) relaunch: Vec<OsString>,
}

/// `--apply-update <pid> --manifest-sha256 <digest> <arguments to open the app with>`.
pub(crate) fn parse(args: &[OsString]) -> Option<Apply> {
    let [flag, pid, option, digest, relaunch @ ..] = args else {
        return None;
    };
    let hash = |value: &OsString| {
        let text = value.to_str()?;
        (text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit())).then(|| text.to_ascii_lowercase())
    };
    if flag != APPLY_ARG || option != MANIFEST_ARG {
        return None;
    }
    // An older Hub can launch a new helper with just the manifest digest.
    let (documents, relaunch) = match relaunch {
        [option, a, b, c, rest @ ..] if option == DOCUMENTS_ARG => (Some([hash(a)?, hash(b)?, hash(c)?]), rest),
        [option, ..] if option == DOCUMENTS_ARG => return None,
        _ => (None, relaunch),
    };
    Some(Apply {
        pid: pid.to_str()?.parse().ok()?,
        manifest_sha256: hash(digest)?,
        documents,
        relaunch: relaunch.to_vec(),
    })
}

/// The install and staging folders, from where the updater runs: only `updater.exe` in the staging folder, so it
/// can't be pointed at another folder.
fn locate(exe: &Path) -> Option<(PathBuf, PathBuf)> {
    let staging = exe.parent()?;
    let named = |path: &Path, name: &str| path.file_name().is_some_and(|found| found.eq_ignore_ascii_case(name));
    if !named(exe, UPDATER) || !named(staging, STAGING) {
        return None;
    }
    Some((staging.parent()?.to_path_buf(), staging.to_path_buf()))
}

/// Runs `--apply-update`, which `main` hands over before anything else: no window, no settings, no single copy lock.
pub fn main(args: Vec<OsString>) {
    let Some(apply) = parse(&args) else { return };
    let Some((install, staging)) = std::env::current_exe().ok().and_then(|exe| locate(&exe)) else {
        return;
    };
    let program = install.join(PROGRAM);
    apply_update(
        &install,
        &staging,
        apply_lock(&staging),
        &|| exited(apply.pid),
        &|folder| crate::selfupdate::verify_installed(folder, &apply.manifest_sha256, apply.documents.as_ref()),
        &|updated| open(&program, &apply.relaunch, updated),
        &|_, _| None,
    );
}

/// The updater from its lock on. Without the lock nothing is changed, and the app is opened again once it has
/// closed, so the servers aren't left unsupervised; one that never closed isn't opened a second time.
fn apply_update(
    install: &Path,
    staging: &Path,
    lock: io::Result<File>,
    exited: &dyn Fn() -> bool,
    verify: &dyn Fn(&Path) -> Result<Vec<File>, String>,
    open: &dyn Fn(bool) -> Result<(), String>,
    faults: &Faults,
) -> Option<String> {
    let Ok(_lock) = lock else {
        if !exited() {
            return None;
        }
        let why = "The update wasn't installed: the updater couldn't begin. Nothing was changed".to_string();
        record_failure(staging, &why);
        let _ = open(false);
        return Some(why);
    };
    swap_in(install, staging, exited, verify, open, faults)
}

fn record_failure(staging: &Path, text: &str) {
    // Never write through an existing link, even if this is the error path from a failed preflight.
    if real_dir(staging) != Ok(true) {
        return;
    }
    let path = staging.join(FAILED);
    let _ = fs::remove_file(&path);
    let _ = File::create_new(path).and_then(|mut file| file.write_all(text.as_bytes()));
}

/// Waits for the old app to end. Only "no such process" counts as ended; one that can't be watched, such as for lack
/// of rights, is taken as still running, so the bound is waited out and nothing changes.
fn exited(pid: u32) -> bool {
    let start = Instant::now();
    if crate::process::wait_for(pid, EXIT_WAIT) {
        return true;
    }
    std::thread::sleep(EXIT_WAIT.saturating_sub(start.elapsed()));
    false
}

/// The app may change process, environment and privileges before its window is ready.
/// Both sides have the same install folder. Windows cannot replace an earlier copy still mapped there.
#[cfg(windows)]
pub(crate) fn ready_name(folder: &Path) -> String {
    use std::os::windows::ffi::OsStrExt;
    let path = folder.canonicalize().as_deref().unwrap_or(folder).as_os_str().to_ascii_lowercase();
    let bytes: Vec<_> = path.encode_wide().flat_map(u16::to_le_bytes).collect();
    let hash = ring::digest::digest(&ring::digest::SHA256, &bytes);
    let id: String = hash.as_ref().iter().map(|byte| format!("{byte:02x}")).collect();
    format!("Local\\ArkServerHub-WindowReady-{id}")
}

#[cfg(windows)]
fn wait_for_window(mut ready: impl FnMut() -> bool, mut failed: impl FnMut() -> Option<String>, limit: Duration) -> Result<(), String> {
    let start = Instant::now();
    let mut shown = None;
    loop {
        // A successful exit can be a renderer or elevation handoff. Keep waiting for its successor.
        if let Some(reason) = failed() {
            return Err(reason);
        }
        // A window that flashes up and immediately crashes must not retire the backup.
        if ready() {
            if shown.get_or_insert_with(Instant::now).elapsed() >= Duration::from_secs(1) {
                return Ok(());
            }
        } else if start.elapsed() >= limit {
            return Err("the window did not confirm startup in time".into());
        } else {
            shown = None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn open(program: &Path, args: &[OsString], updated: bool) -> Result<(), String> {
    let mut child = std::process::Command::new(program)
        .args(args)
        .spawn()
        .map_err(|error| error.to_string())?;
    if !updated {
        // A previous version need not know the readiness protocol.
        drop(child);
        return Ok(());
    }
    if matches!(args, [arg] if arg == "--version") {
        // The signed upgrade test runs the program without a window or user settings.
        let status = child.wait().map_err(|error| error.to_string())?;
        return status.success().then_some(()).ok_or_else(|| status.to_string());
    }
    #[cfg(windows)]
    {
        let name = ready_name(program.parent().ok_or("the installation folder is missing")?);
        // A healthy hidden window waits 30 seconds before signalling. Allow extra time for a slow host or UAC.
        wait_for_window(
            || crate::process::lock_held(&name),
            || {
                child
                    .try_wait()
                    .ok()
                    .flatten()
                    .filter(|status| !status.success())
                    .map(|status| status.to_string())
            },
            Duration::from_secs(120),
        )?;
    }
    Ok(())
}

/// The lock file, opened so no other program can open it meanwhile. On Linux, where the app installs nothing in
/// place, it is an ordinary file.
pub(crate) fn open_lock(staging: &Path, create: bool) -> io::Result<File> {
    let path = staging.join(LOCK);
    if fs::symlink_metadata(&path).is_ok_and(|meta| !meta.is_file() || reparse_point(&meta)) {
        return Err(io::Error::new(ErrorKind::InvalidInput, "the update lock isn't an ordinary file"));
    }
    let mut options = OpenOptions::new();
    options.write(true).create(create);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.share_mode(0).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let lock = options.open(path)?;
    let meta = lock.metadata()?;
    if !meta.is_file() || reparse_point(&meta) {
        return Err(io::Error::new(ErrorKind::InvalidInput, "the update lock isn't an ordinary file"));
    }
    Ok(lock)
}

// A second Hub may briefly own the lock while checking whether this helper is starting.
// It will see our mapped executable and yield without touching the staged files.
fn apply_lock(staging: &Path) -> io::Result<File> {
    let start = Instant::now();
    loop {
        match open_lock(staging, true) {
            Err(e) if e.raw_os_error() == Some(32) && start.elapsed() < Duration::from_secs(2) => {
                std::thread::sleep(Duration::from_millis(25));
            }
            result => return result,
        }
    }
}

// During handoff the old Hub still pins updater.exe against writes. Before that
// pin is released Windows maps the helper image, which also denies write access.
// Check only after taking the lock, without writing or truncating the file.
#[cfg(windows)]
fn helper_in_use(staging: &Path) -> Result<bool, String> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let helper = staging.join(UPDATER);
    match OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&helper)
    {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) if held_open(&error) => {
            ordinary_file(&helper)?;
            if fs::symlink_metadata(&helper).is_ok_and(|meta| meta.permissions().readonly()) {
                return Err(format!("{} is read-only ({error})", helper.display()));
            }
            Ok(true)
        }
        Err(error) => Err(format!("{} can't be checked ({error})", helper.display())),
    }
}

/// Whether Windows refused because another program holds the file open.
fn held_open(error: &io::Error) -> bool {
    const ACCESS_DENIED: i32 = 5;
    const SHARING_VIOLATION: i32 = 32;
    cfg!(windows) && matches!(error.raw_os_error(), Some(ACCESS_DENIED | SHARING_VIOLATION))
}

/// Renames `from` over `to`, again for up to `HELD_WAIT` while another program holds either.
fn rename_over(from: &Path, to: &Path) -> io::Result<()> {
    let began = Instant::now();
    loop {
        match fs::rename(from, to) {
            Err(error) if held_open(&error) && began.elapsed() < HELD_WAIT => std::thread::sleep(Duration::from_millis(100)),
            done => return done,
        }
    }
}

/// The first shipped file beside the program that another program holds open, so it couldn't be replaced. The
/// program itself is left out: it is this app, replaced only once the app has closed.
pub(crate) fn held(install: &Path) -> Option<String> {
    // What renaming another file over it needs: it isn't written to, and it can be deleted.
    let replaceable = |path: &Path| -> io::Result<()> {
        OpenOptions::new().write(true).open(path)?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const DELETE: u32 = 0x0001_0000;
            OpenOptions::new().access_mode(DELETE).open(path)?;
        }
        Ok(())
    };
    SHIPPED[1..].iter().find_map(|name| match replaceable(&install.join(name)) {
        Err(error) if held_open(&error) => Some(format!("{name} {IN_USE}")),
        _ => None,
    })
}

/// Whether `path` is a folder this app made: a real one, not a link or junction that leads elsewhere. One that
/// isn't there is not; anything else in its place stops what was about to read or change it.
fn real_dir(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !reparse_point(&metadata) => Ok(true),
        Ok(_) => Err(format!("{} isn't a folder this app made", path.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("{} can't be read ({error})", path.display())),
    }
}

/// Whether Windows marks it a reparse point (a junction, link or mount), asked of the attribute itself rather than
/// of how the file type reads.
fn reparse_point(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}

pub(crate) fn ordinary_file(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && !reparse_point(&metadata) => Ok(()),
        Ok(_) => Err(format!("{} isn't an ordinary file", path.display())),
        Err(error) => Err(format!("{} can't be read ({error})", path.display())),
    }
}

/// Validate the installed set before downloading and again immediately before taking backups.
pub(crate) fn check_install(install: &Path) -> Result<(), String> {
    for name in SHIPPED {
        ordinary_file(&install.join(name)).map_err(|why| format!("{why}. Extract the full Windows release and try again"))?;
    }
    Ok(())
}

/// Whether a folder's listing has anything in it; an entry that can't be read is an error, not an entry.
fn any_entry<T>(mut entries: impl Iterator<Item = io::Result<T>>, folder: &Path) -> Result<bool, String> {
    match entries.next() {
        None => Ok(false),
        Some(Ok(_)) => Ok(true),
        Some(Err(error)) => Err(format!("{} can't be read ({error})", folder.display())),
    }
}

/// A point the tests stop the updater at: failing that step, or ending there as if the updater were killed.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(not(test), allow(dead_code))]
enum Fault {
    Fail,
    Die,
}

/// Asked before each file is backed up, replaced or put back, with the step and the file's name.
type Faults<'a> = dyn Fn(&str, &str) -> Option<Fault> + 'a;

/// Why the updater stopped early: an error to say, or killed by a test.
enum Stop {
    Failed(String),
    Died,
}

fn step(faults: &Faults, step: &str, name: &str, act: impl FnOnce() -> io::Result<()>) -> Result<(), Stop> {
    match faults(step, name) {
        Some(Fault::Die) => Err(Stop::Died),
        Some(Fault::Fail) => Err(Stop::Failed(format!("{name} couldn't be {step} (a test stopped it)"))),
        None => act().map_err(|error| {
            Stop::Failed(if held_open(&error) {
                format!("{name} {IN_USE}, then install it again")
            } else {
                format!("{name} couldn't be {step} ({error})")
            })
        }),
    }
}

/// The updater's steps once it holds the lock. `exited` waits for the old app to end; `open` opens the app from the
/// install folder and says whether it started. Returns what `failed.txt` was given, if anything failed.
fn swap_in(
    install: &Path,
    staging: &Path,
    exited: &dyn Fn() -> bool,
    verify: &dyn Fn(&Path) -> Result<Vec<File>, String>,
    open: &dyn Fn(bool) -> Result<(), String>,
    faults: &Faults,
) -> Option<String> {
    // If even this can't be written, the reason is lost: the app's own log needs its settings, which the updater
    // doesn't load. The start-up still finds a whole set either way.
    let failed = |text: String| {
        record_failure(staging, &text);
        Some(text)
    };
    // Opens the old version again, after nothing was changed or the old set was put back. The reason is written
    // first, so the app that opens finds it.
    let reopen = |why: String| {
        failed(why.clone());
        match open(false) {
            Ok(()) => Some(why),
            Err(error) => failed(format!(
                "{why}. The app couldn't be opened again ({error}), so open Ark Server Hub yourself"
            )),
        }
    };
    if !exited() {
        return failed("The update wasn't installed: the app didn't close within 3 minutes. Nothing was changed".into());
    }
    // The parent released its pins on exit. Reject staging changes before replacing
    // anything, then verify the installed bytes once more just before launch.
    if let Err(why) = preflight(install, staging) {
        return reopen(format!("The update wasn't installed: {why}. Nothing was changed"));
    }
    let new = staging.join(NEW);
    if let Err(why) = verify(&new) {
        return reopen(format!("The staged files failed verification ({why}). Nothing was changed"));
    }
    // Copied whole and then renamed in one step, so a backup cut short is never taken for the old set.
    let (part, old) = (staging.join(OLD_PART), staging.join(OLD));
    let backed_up = fs::create_dir(&part)
        .map_err(|error| Stop::Failed(format!("the backup folder couldn't be made ({error})")))
        .and_then(|()| {
            ORDER.iter().try_for_each(|name| {
                step(faults, "backed up", name, || {
                    // A file that appeared after the directory was created is never ours to overwrite.
                    let mut source = File::open(install.join(name))?;
                    let mut backup = File::create_new(part.join(name))?;
                    io::copy(&mut source, &mut backup)?;
                    backup.sync_all()
                })
            })
        })
        .and_then(|()| step(faults, "backed up", OLD, || fs::rename(&part, &old)));
    match backed_up {
        Ok(()) => {}
        Err(Stop::Died) => return None,
        Err(Stop::Failed(why)) => {
            // The normal cleanup checks the contents of old.part before removing anything.
            return reopen(format!("The update wasn't installed: {why}. Nothing was changed"));
        }
    }
    let marker = staging.join(VERIFYING);
    if let Err(error) = File::create_new(&marker) {
        return reopen(format!("The update couldn't record its progress ({error}). Nothing was changed"));
    }
    let mut done = 0;
    let replaced = ORDER.iter().try_for_each(|name| {
        step(faults, "replaced", name, || rename_over(&new.join(name), &install.join(name)))?;
        done += 1;
        Ok(())
    });
    let why = match replaced {
        Err(Stop::Died) => return None,
        Err(Stop::Failed(why)) => format!("The update wasn't installed: {why}"),
        // Done: the lock goes as the updater ends, and the backups stay for the new version's start-up, which removes
        // the staging folder once it is up (`settle`).
        Ok(()) => match verify(install) {
            // Keep the files pinned and rollback armed until the actual desktop confirms readiness.
            Ok(_pins) => match open(true) {
                Ok(()) => {
                    if let Err(error) = fs::remove_file(&marker) {
                        return failed(format!(
                            "The update couldn't record startup ({error}). The previous version is kept for recovery"
                        ));
                    }
                    return None;
                }
                Err(error) => format!("The new version didn't start ({error})"),
            },
            Err(why) => format!("The new files failed their final check ({why})"),
        },
    };
    // If a slow window is still mapped at timeout, undo attempts PROGRAM first. Windows refuses
    // that replacement, so all six files and the complete recovery copy stay together.
    match undo(install, &old, &ORDER[..done], faults) {
        Ok(()) => reopen(format!("{why}. The previous version was put back")),
        Err(Stop::Died) => None,
        Err(Stop::Failed(stuck)) => {
            let message = format!(
                "{why}, and putting the previous version back stopped: {stuck}. Close the app, then copy the files in {} over the ones in {}",
                old.display(),
                install.display()
            );
            // Never run a rejected executable, even when Windows won't let us put the old one back.
            if done == ORDER.len() {
                failed(message)
            } else {
                reopen(message)
            }
        }
    }
}

/// Puts back exactly the files the updater replaced, the last one first, so the program goes back before any other
/// file, and nothing it never touched can stop it. Then the backups go; any left behind match what is installed.
fn undo(install: &Path, old: &Path, replaced: &[&str], faults: &Faults) -> Result<(), Stop> {
    for name in replaced.iter().rev() {
        step(faults, "put back", name, || rename_over(&old.join(name), &install.join(name)))?;
    }
    // Set the unused copies aside for allowlisted cleanup. Never recursively remove
    // an unexpected file that appeared during the rollback.
    let _ = fs::rename(old, old.with_file_name(OLD_DONE));
    Ok(())
}

/// The new folder holds exactly the six shipped files, and the install folder all six old ones, each an ordinary file.
fn preflight(install: &Path, staging: &Path) -> Result<(), String> {
    let new = staging.join(NEW);
    for folder in [staging, new.as_path()] {
        if !real_dir(folder)? {
            return Err(format!("{} is missing", folder.display()));
        }
    }
    // The backups' folders are made here, so neither may be there yet, as a folder or as a link to one elsewhere.
    for folder in [staging.join(OLD_PART), staging.join(OLD)] {
        if real_dir(&folder)? {
            return Err(format!("{} is already there", folder.display()));
        }
    }
    let mut staged: Vec<String> = fs::read_dir(&new)
        .and_then(|entries| {
            entries
                .take(SHIPPED.len() + 1)
                .map(|entry| entry.map(|e| e.file_name().to_string_lossy().into_owned()))
                .collect()
        })
        .map_err(|error| format!("the new files can't be read ({error})"))?;
    staged.sort();
    let mut wanted = SHIPPED.map(str::to_string);
    wanted.sort();
    if staged != wanted {
        return Err("the new files aren't exactly the six an app release has".into());
    }
    for name in SHIPPED {
        ordinary_file(&new.join(name))?;
    }
    check_install(install)
}

/// At start-up, after an updater stopped part way: puts each backed-up file back by renaming it over the one in the
/// install folder, the program first, so an update half put back no longer counts as installed, and the backup folder
/// goes once it is empty. A file that was never replaced is left alone and only its backup goes, as it may be in
/// use: this app's own program, or an `arkhub.exe` a CLI or MCP session runs, which Windows won't let anything replace.
fn put_back(install: &Path, old: &Path) -> Result<(), String> {
    // Everything is read and compared first, so a backup that can't be read stops it before any backup is used up.
    let mut plan = Vec::new();
    for name in ORDER.iter().rev() {
        let (backup, target) = (old.join(name), install.join(name));
        match fs::symlink_metadata(&backup) {
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("{} can't be read ({error})", backup.display())),
        }
        let unchanged = same(&backup, &target)?;
        plan.push((name, backup, target, unchanged));
    }
    for (name, backup, target, unchanged) in plan {
        let back = if unchanged {
            while_held(|| fs::remove_file(&backup))
        } else {
            replace_for_rollback(install, name, &backup, &target)
        };
        back.map_err(|error| format!("{name} couldn't be put back ({error})"))?;
    }
    fs::remove_dir(old).map_err(|error| format!("{} can't be removed ({error})", old.display()))
}

#[cfg_attr(not(windows), allow(unused_variables))]
fn replace_for_rollback(install: &Path, name: &str, backup: &Path, target: &Path) -> io::Result<()> {
    match fs::rename(backup, target) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(error)
            if name == PROGRAM
                && held_open(&error)
                && fs::symlink_metadata(target).is_ok_and(|meta| meta.is_file() && !crate::paths::is_reparse(&meta)) =>
        {
            // Windows rejects renaming over a mapped running .exe, but NTFS allows renaming the running
            // image aside first so the previous binary can take its place and the next launch removes it.
            let aside = install.join(REPLACED_PROGRAM);
            if fs::symlink_metadata(&aside).is_ok() {
                ordinary_file(&aside).map_err(io::Error::other)?;
                let _ = fs::remove_file(&aside);
            }
            while_held(|| fs::rename(target, &aside))?;
            if let Err(put_error) = while_held(|| fs::rename(backup, target)) {
                let _ = fs::rename(&aside, target);
                return Err(put_error);
            }
            Ok(())
        }
        Err(_) => while_held(|| fs::rename(backup, target)),
    }
}

fn clear_replaced_program(install: &Path) {
    let aside = install.join(REPLACED_PROGRAM);
    if ordinary_file(&aside).is_ok() {
        let _ = fs::remove_file(aside);
    }
}

/// Whether `installed` holds the same bytes as `backup`. One that isn't there doesn't. The backup is read either way,
/// so one that can't be is found before anything is put back.
fn same(backup: &Path, installed: &Path) -> Result<bool, String> {
    let digest = crate::release_sig::sha256_file;
    ordinary_file(backup)?;
    let backed_up = digest(backup)?;
    match fs::symlink_metadata(installed) {
        Ok(_) => ordinary_file(installed)?,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("{} can't be read ({error})", installed.display())),
    }
    Ok(backed_up == digest(installed)?)
}

/// What this start found the updater had left. Each holds `failed.txt`, if there was one.
#[derive(Debug, PartialEq)]
pub(crate) enum Found {
    /// No staging folder: nothing under way, and nothing beside the program is touched.
    Nothing,
    /// The updater is at work; left alone this start.
    Busy,
    /// Nothing had been changed, or the update finished: the staging folder is gone.
    Cleared(Option<String>),
    /// Stopped before the program was replaced: the old set is back.
    PutBack(Option<String>),
    /// The program was replaced, so every other file was too: this is the new version.
    Finished(Option<String>),
    /// Something couldn't be read, put back or removed; everything else is left as it is.
    Problem(String),
}

/// Reads what the updater left in `staging` and settles it, touching only the six shipped names and the staging
/// folder. `old.part` and `old.done` are never read; they go with the staging folder.
pub(crate) fn settle(install: &Path, staging: &Path) -> Found {
    let read = || -> Result<Found, String> {
        clear_replaced_program(install);
        // A file of that name isn't one this app made.
        if fs::symlink_metadata(staging).is_ok_and(|metadata| metadata.is_file()) || !real_dir(staging)? {
            return Ok(Found::Nothing);
        }
        // Hold this lock through recovery. A second copy with another data root can be using the
        // same install folder, and must not start a second rollback halfway through this one.
        const SHARING_VIOLATION: i32 = 32;
        let guard = match open_lock(staging, true) {
            Ok(file) => file,
            Err(error) if error.raw_os_error() == Some(SHARING_VIOLATION) => return Ok(Found::Busy),
            Err(error) => return Err(format!("{} can't be locked ({error})", staging.join(LOCK).display())),
        };
        #[cfg(windows)]
        if helper_in_use(staging)? {
            return Ok(Found::Busy);
        }
        // Everything the choice rests on is read only from here, once the updater is known not to be at work, and
        // each folder is checked before any row is chosen, so a link anywhere stops it with everything kept.
        #[cfg(test)]
        test_point("lock free")?;
        let (old, new) = (staging.join(OLD), staging.join(NEW));
        real_dir(staging)?;
        let has_old = real_dir(&old)?;
        real_dir(&new)?;
        let failed = read_failed(staging)?;
        let listing = |folder: &Path| fs::read_dir(folder).map_err(|error| format!("{} can't be read ({error})", folder.display()));
        let backups = has_old && any_entry(listing(&old)?, &old)?;
        let verifying = match fs::symlink_metadata(staging.join(VERIFYING)) {
            Ok(_) => true,
            Err(error) if error.kind() == ErrorKind::NotFound => false,
            Err(error) => return Err(format!("Can't check the update status ({error})")),
        };
        let found = if !backups {
            Found::Cleared(failed.clone())
        } else if !verifying && replaced(install, &old)? {
            // A scanner or another process may have removed a companion after the swap.
            // Never retire the only complete backup in that case.
            check_install(install)?;
            Found::Finished(failed.clone())
        } else {
            put_back(install, &old)
                .map_err(|why| format!("An update didn't finish and the previous version couldn't be put back: {why}"))?;
            Found::PutBack(failed.clone())
        };
        let cleared = (|| {
            if matches!(found, Found::Finished(_)) {
                // Out of the way in one step first, so a removal cut short can't leave backups that read as not
                // installed.
                fs::rename(&old, staging.join(OLD_DONE)).map_err(|error| format!("{} can't be moved ({error})", old.display()))?;
                #[cfg(test)]
                test_point("retired")?;
            }
            clean_staging(staging, guard)
        })();
        // What the updater said isn't lost when tidying up fails too.
        cleared.map_err(|why| failed.map_or_else(|| why.clone(), |failed| format!("{failed}. {why}")))?;
        Ok(found)
    };
    read().unwrap_or_else(Found::Problem)
}

/// A folder of the expected name might also contain someone's own files. Never recursively
/// remove an unknown directory or follow a link during cleanup.
pub(crate) fn clean_staging(staging: &Path, guard: File) -> Result<(), String> {
    let entries = |dir: &Path| {
        let entries = fs::read_dir(dir)
            .and_then(|files| {
                files
                    .take(17)
                    .map(|item| item.map(|entry| entry.path()))
                    .collect::<io::Result<Vec<_>>>()
            })
            .map_err(|error| format!("{} can't be read ({error})", dir.display()))?;
        if entries.len() > 16 {
            return Err(format!(
                "{} contains more files than an update should. Check the folder before restarting",
                dir.display()
            ));
        }
        Ok(entries)
    };
    let unknown = |path: &Path| {
        format!(
            "{} isn't part of the update. Move it out of the update folder and restart the app",
            path.display()
        )
    };
    let mut files = Vec::new();
    let mut folders = Vec::new();
    if !real_dir(staging)? {
        return Ok(());
    }
    for path in entries(staging)? {
        let name = path.file_name().and_then(|s| s.to_str()).ok_or_else(|| unknown(&path))?;
        if matches!(name, NEW | OLD | OLD_PART | OLD_DONE) {
            if real_dir(&path)? {
                for file in entries(&path)? {
                    if !file.file_name().and_then(|s| s.to_str()).is_some_and(|s| SHIPPED.contains(&s)) {
                        return Err(unknown(&file));
                    }
                    ordinary_file(&file)?;
                    files.push(file);
                }
                folders.push(path);
            }
        } else if name == LOCK {
            // Keep this handle until every other file and subdirectory is gone.
            continue;
        } else if matches!(name, UPDATER | FAILED | VERIFYING | "SHA256SUMS.txt" | "SHA256SUMS.txt.minisig")
            || name
                .strip_prefix("ark-server-hub-")
                .and_then(|n| n.strip_suffix(".zip"))
                .is_some_and(|version| crate::appupdate::newer(version, "0.0.0-0"))
        {
            ordinary_file(&path)?;
            files.push(path);
        } else {
            return Err(unknown(&path));
        }
    }
    for path in files {
        fs::remove_file(&path).map_err(|error| format!("{} can't be removed ({error})", path.display()))?;
    }
    for path in folders {
        fs::remove_dir(&path).map_err(|error| format!("{} can't be removed ({error})", path.display()))?;
    }
    drop(guard);
    let lock = staging.join(LOCK);
    fs::remove_file(&lock).map_err(|error| format!("{} can't be removed ({error})", lock.display()))?;
    fs::remove_dir(staging).map_err(|error| format!("{} can't be removed ({error})", staging.display()))
}

/// Run by `settle` at a named point, where a test changes what is on disk or stops it.
#[cfg(test)]
type Hook = Box<dyn Fn(&str) -> Result<(), String>>;

#[cfg(test)]
thread_local! {
    static STOP_AT: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn test_point(point: &str) -> Result<(), String> {
    STOP_AT.with(|hook| hook.borrow().as_ref().map_or(Ok(()), |hook| hook(point)))
}

/// Whether the program in the install folder is no longer the backed-up one: it is renamed in last, so then every
/// other file is new too.
fn replaced(install: &Path, old: &Path) -> Result<bool, String> {
    let backup = old.join(PROGRAM);
    match fs::symlink_metadata(&backup) {
        Ok(_) => {}
        // Put back first of all, so the program is the old one.
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("{} can't be read ({error})", backup.display())),
    }
    let program = install.join(PROGRAM);
    if fs::symlink_metadata(&program).is_err_and(|e| e.kind() == ErrorKind::NotFound) {
        return Ok(false);
    }
    Ok(!same(&backup, &program)?)
}

fn read_failed(staging: &Path) -> Result<Option<String>, String> {
    let path = staging.join(FAILED);
    if fs::symlink_metadata(&path).is_ok() {
        ordinary_file(&path)?;
    }
    let mut text = String::new();
    match File::open(&path).and_then(|file| file.take(4096).read_to_string(&mut text)) {
        Ok(_) => Ok(Some(text.trim().to_string())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{} can't be read ({error})", staging.join(FAILED).display())),
    }
}

#[cfg(test)]
mod tests;
