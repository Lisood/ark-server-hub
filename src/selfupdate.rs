//! Gets a newer release of the app ready to install, on Windows. The release's zip, checksum list and signature are
//! downloaded into the staging folder beside the program and checked before anything is unpacked or run; the new
//! program must answer before it is used. The app never replaces its own files: on "Restart now" it starts a copy of
//! the new program as the updater (`updater`) and closes, and the updater swaps the files once the app has ended.
//! Whatever fails here, nothing in the install folder has changed, and the release page still offers the download.
//!
//! Servers are not touched: a close leaves them running and the next start picks them back up (see `restart`).

use crate::appupdate::{Asset, Release, MAX_ARCHIVE, MAX_SIGNATURE, MAX_SUMS};
use crate::engine::{lock, State};
use crate::release_sig::{self, ReleaseKey};
use crate::updater::{Found, APPLY_ARG, CLI, MANIFEST, NEW, PROGRAM, SHIPPED, STAGING, UPDATER};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const ZIP_FOLDER: &str = "ark-server-hub/";
const SUMS: &str = "SHA256SUMS.txt";
const SIGNATURE: &str = "SHA256SUMS.txt.minisig";
const MAX_MANIFEST: u64 = 64 * 1024;
const MAX_UNPACKED: u64 = 1024 * 1024 * 1024;
/// How long the new program gets to say its version and end before it counts as not starting.
const PROBE_WAIT: Duration = Duration::from_secs(30);
const PROGRESS_STEP: Duration = Duration::from_millis(250);
/// The longest a download may wait for its next bytes.
const STALL: Duration = Duration::from_secs(15);
/// The error a cancelled download ends with, which is no failure to report.
const CANCELLED: &str = "the download was cancelled";

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) enum Stage {
    #[default]
    Idle,
    Downloading {
        done: u64,
        total: u64,
    },
    Verifying,
    /// Getting the checked files and the updater ready in the staging folder.
    Installing,
    /// Ready: the updater installs it once the app has closed.
    Installed,
    Failed(String),
}

impl Stage {
    fn busy(&self) -> bool {
        matches!(self, Stage::Downloading { .. } | Stage::Verifying | Stage::Installing)
    }
}

/// What the install looks like now, for the window.
#[derive(Clone, Debug, Default)]
pub(crate) struct Progress {
    pub(crate) version: String,
    /// The page of the release being installed, still offered when the install fails.
    pub(crate) page: String,
    pub(crate) stage: Stage,
    /// Cancel was clicked; the download stops at its next bytes, or when it stalls (`STALL`).
    pub(crate) cancelling: bool,
}

#[derive(Default)]
struct Inner {
    progress: Progress,
    installed: Option<Prepared>,
    /// Set only when the user clicks Restart now, and taken once by the window to start its close.
    restart: bool,
    /// How this start's pass over what an earlier update left went; none until it has run.
    previous: Option<Result<(), String>>,
}

/// Keep the staging lock and the verified files open while the user decides when to restart.
#[derive(Debug)]
struct Prepared {
    folder: PathBuf,
    manifest_sha256: String,
    documents: [String; 3],
    lock: Option<File>,
    _pins: Vec<File>,
}

fn download_size(release: &Release) -> u64 {
    release
        .package
        .as_ref()
        .map_or(0, |p| p.archive.size.saturating_add(p.sums.size).saturating_add(p.signature.size))
}

/// One install at a time, on its own worker, started by a click.
#[derive(Clone)]
pub(crate) struct Installer {
    inner: Arc<Mutex<Inner>>,
    /// The keys a release must be signed with to be installed. Never a test key.
    keys: Arc<Vec<ReleaseKey>>,
    cancel: Arc<AtomicBool>,
}

impl Default for Installer {
    fn default() -> Self {
        Self::with_keys(release_sig::embedded_keys())
    }
}

/// Marks the install failed if its worker ends without saying how it went, such as on a panic.
struct Unfinished {
    state: Arc<Mutex<Inner>>,
    wake: Arc<dyn Fn() + Send + Sync>,
    finished: bool,
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let mut inner = lock(&self.state);
        if inner.progress.stage.busy() {
            inner.progress.stage = Stage::Failed("the install stopped unexpectedly. Nothing in the app's folder was changed".into());
            drop(inner);
            (self.wake)();
        }
    }
}

impl Installer {
    /// Test keys are dropped: their secret isn't kept offline, so nothing they signed is installed.
    pub(crate) fn with_keys(keys: Vec<ReleaseKey>) -> Self {
        Self {
            inner: Arc::default(),
            keys: Arc::new(keys.into_iter().filter(|key| !key.test).collect()),
            cancel: Arc::default(),
        }
    }

    /// Whether this build may install a release itself. Not while it trusts only test keys, nor off Windows.
    pub(crate) fn available(&self) -> bool {
        cfg!(windows) && !self.keys.is_empty()
    }

    pub(crate) fn progress(&self) -> Progress {
        lock(&self.inner).progress.clone()
    }

    /// Takes the installer for `release`. False while an install runs or waits for its restart.
    fn claim(&self, release: &Release) -> bool {
        let mut inner = lock(&self.inner);
        if !matches!(inner.progress.stage, Stage::Idle | Stage::Failed(_)) {
            return false;
        }
        let total = download_size(release);
        inner.progress = Progress {
            version: release.version.clone(),
            page: release.page.clone(),
            stage: Stage::Downloading { done: 0, total },
            cancelling: false,
        };
        (inner.installed, inner.restart) = (None, false);
        self.cancel.store(false, Ordering::SeqCst);
        true
    }

    /// Downloads, checks and stages `release` on a worker. `settled` is asked again before the updater is made ready,
    /// as the download takes a while; `wake` redraws the window after each step.
    pub(crate) fn start(
        &self,
        release: Release,
        revert_to: Option<String>,
        settled: impl Fn() -> Result<(), String> + Send + 'static,
        failed: impl Fn(String) + Send + 'static,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<(), String> {
        if !self.available() {
            return Err("This version can't check an update's signature itself, so get it from the release page".into());
        }
        match &lock(&self.inner).previous {
            None => return Err("The app is still checking what an earlier update left. Try again in a moment".into()),
            Some(Err(why)) => return Err(why.clone()),
            Some(Ok(())) => {}
        }
        let folder = install_folder()?;
        if !self.claim(&release) {
            return Err("An update is already being installed".to_string());
        }
        let me = self.clone();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(wake);
        let spawned = std::thread::Builder::new().name("app-update".into()).spawn(move || {
            let mut worker = Unfinished {
                state: me.inner.clone(),
                wake: wake.clone(),
                finished: false,
            };
            let report = |stage| {
                lock(&me.inner).progress.stage = stage;
                wake();
            };
            let to_verify = || {
                let verifying = me.begin_verify();
                wake();
                verifying
            };
            let job = Job {
                folder: &folder,
                release: &release,
                current: env!("CARGO_PKG_VERSION"),
                revert_to: revert_to.as_deref(),
                keys: &me.keys,
                cancel: &me.cancel,
                to_verify: &to_verify,
            };
            let result = install(&job, &download, &probe, &settled, &report);
            let mut inner = lock(&me.inner);
            // A retry can start as soon as we release this lock. The old worker's drop guard must
            // never mark that new download as failed.
            worker.finished = true;
            let mut failure = None;
            match result {
                Ok(prepared) => {
                    inner.installed = Some(prepared);
                    inner.progress.stage = Stage::Installed;
                }
                Err(error) if error == CANCELLED => inner.progress = Progress::default(),
                Err(error) => {
                    inner.progress.cancelling = false;
                    inner.progress.stage = Stage::Failed(error.clone());
                    failure = Some(format!("Couldn't install version {}: {error}", release.version));
                }
            }
            drop(inner);
            if let Some(message) = failure {
                failed(message);
            }
            wake();
        });
        spawned.map(drop).map_err(|error| {
            lock(&self.inner).progress.stage = Stage::Failed(format!("the install couldn't start ({error})"));
            format!("The install couldn't start ({error})")
        })
    }

    /// Moves a finished download on to its checks, unless Cancel came first. Under the same lock as `cancel`, so the
    /// two can't both win.
    fn begin_verify(&self) -> bool {
        let mut inner = lock(&self.inner);
        if self.cancel.load(Ordering::SeqCst) {
            return false;
        }
        inner.progress.stage = Stage::Verifying;
        true
    }

    /// Stops a download under way. What was downloaded is removed and the app's files are not touched.
    pub(crate) fn cancel(&self) {
        let mut inner = lock(&self.inner);
        if matches!(inner.progress.stage, Stage::Downloading { .. }) {
            inner.progress.cancelling = true;
            self.cancel.store(true, Ordering::SeqCst);
        }
    }

    /// True once per restart request.
    pub(crate) fn take_restart(&self) -> bool {
        std::mem::take(&mut lock(&self.inner).restart)
    }

    /// Asks for a restart, including after an earlier close was called off.
    pub(crate) fn ask_restart(&self) {
        let mut inner = lock(&self.inner);
        inner.restart = inner.progress.stage == Stage::Installed;
    }

    /// Puts the install at `stage`, to see how the window shows it.
    #[cfg(test)]
    pub(crate) fn set_stage(&self, version: &str, page: &str, stage: Stage) {
        lock(&self.inner).progress = Progress {
            version: version.to_string(),
            page: page.to_string(),
            stage,
            cancelling: false,
        };
    }

    /// A shipped file beside the program that a CLI or MCP session holds open, which the updater couldn't replace, so
    /// the restart waits for it. Opens the five files, so it is asked on a click, not every frame.
    pub(crate) fn file_in_use(&self) -> Option<String> {
        install_folder().ok().and_then(|folder| crate::updater::held(&folder))
    }

    /// Marks an update as staged in `folder`, ready for its restart, to see what the restart does.
    #[cfg(test)]
    pub(crate) fn set_installed(&self, folder: &Path) {
        lock(&self.inner).installed = Some(Prepared {
            folder: folder.to_path_buf(),
            manifest_sha256: String::new(),
            documents: Default::default(),
            lock: None,
            _pins: Vec::new(),
        });
    }

    /// Forgets a failure that has been read.
    pub(crate) fn dismiss(&self) {
        let mut inner = lock(&self.inner);
        if matches!(inner.progress.stage, Stage::Failed(_)) {
            inner.progress.stage = Stage::Idle;
        }
    }

    /// Starts the updater, which waits for this copy to end, then swaps the files and opens the app again. Called once
    /// the close is settled; if it can't be started, nothing has changed and the app stays open.
    ///
    /// Running servers are left as any close leaves them: they are separate processes, not tied to this one by a job
    /// or console (`conpty::spawn`), shutting the host down doesn't stop them (`host_runtime::shutdown`), and the
    /// reopened app reconnects to them at start (`Engine::adopt_running_with`).
    pub(crate) fn restart(&self, background: bool) -> Result<(), String> {
        let mut inner = lock(&self.inner);
        let Some(mut prepared) = inner.installed.take() else {
            return Err("No update is waiting to be installed".to_string());
        };
        let reopen = relaunch_args(
            background,
            std::process::id(),
            crate::process::affinity_args(),
            crate::roots::explicit_root(),
        );
        // A test run starts nothing, and says what the app would have been opened with.
        let started = if crate::roots::test_run() {
            let said: Vec<_> = reopen.iter().map(|arg| arg.to_string_lossy()).collect();
            Err(format!(
                "not started in a test run; it would reopen the app with: {}",
                said.join(" ")
            ))
        } else {
            // The helper takes over the lock. Keep all files pinned until it has started.
            drop(prepared.lock.take());
            start_updater(&prepared, &reopen)
        };
        started.map_err(|error| {
            let mut why = format!("the updater couldn't be started ({error}). Nothing was changed");
            if !prepared._pins.is_empty() {
                let staging = prepared.folder.join(STAGING);
                // No helper started. Release our handles before normal locked staging recovery.
                let folder = prepared.folder.clone();
                drop(prepared);
                match crate::updater::settle(&folder, &staging) {
                    Found::Busy => why.push_str(". Another update is running. Restart the app before retrying"),
                    Found::Problem(cleanup) => why.push_str(&format!(". Restart the app to finish clearing the download. {cleanup}")),
                    _ => {}
                }
            }
            inner.progress.stage = Stage::Failed(why.clone());
            format!("Couldn't install version {}: {why}", inner.progress.version)
        })
    }

    /// This start's pass over what an earlier update left in `folder` (none when the app can't install there). An
    /// install waits for it, and is refused while it left something it couldn't settle.
    pub(crate) fn settle_previous(&self, folder: Option<&Path>) -> Found {
        let found = folder.map_or(Found::Nothing, |folder| crate::updater::settle(folder, &folder.join(STAGING)));
        lock(&self.inner).previous = Some(match &found {
            Found::Busy => Err("The updater is still at work. Restart the app once it has finished, then try again".into()),
            Found::Problem(why) => Err(why.clone()),
            _ => Ok(()),
        });
        found
    }

    /// As `settle_previous`, asked again every `every` while the updater still holds its lock, as the one that opened
    /// this copy is ending just then. Still held after `tries`, it is left for the next start, quietly.
    fn settle_once_free(&self, folder: Option<&Path>, every: Duration, tries: u32) -> Found {
        let mut found = self.settle_previous(folder);
        for _ in 1..tries {
            if found != Found::Busy {
                break;
            }
            std::thread::sleep(every);
            found = self.settle_previous(folder);
        }
        found
    }

    /// Settles what an earlier update left, once this copy is really up, in every build, and tells the person what
    /// the updater couldn't do. On its own worker, so the waits for the updater hold nothing up.
    pub(crate) fn finish_previous(&self, engine: &crate::engine::Engine) {
        let folder = install_folder().ok();
        // The window has appeared (or survived the hidden-start grace period). Hold the signal until
        // the updater drops its lock. Renderer and administrator handoffs end up here too.
        #[cfg(windows)]
        let _ready = folder
            .as_deref()
            .and_then(|path| crate::process::hold_lock(&crate::updater::ready_name(path)));
        let found = self.settle_once_free(folder.as_deref(), Duration::from_secs(2), 30);
        if found == Found::Finished(None) {
            engine.toast(format!("Ark Server Hub updated to version {}", env!("CARGO_PKG_VERSION")));
        } else if let Some(told) = told(found) {
            engine.fail(None, &told);
        }
    }
}

/// What the person is told of what this start found: why an update wasn't installed, or what couldn't be settled.
/// The updater at work, or nothing to say, is quiet.
fn told(found: Found) -> Option<String> {
    match found {
        Found::Nothing | Found::Busy => None,
        Found::Cleared(failed) | Found::Finished(failed) => failed,
        Found::PutBack(failed) => Some(failed.map_or_else(
            || "The update wasn't finished. Close and reopen the Hub to run the restored version.".into(),
            |failed| format!("{failed}. Close and reopen the Hub to run the restored version."),
        )),
        Found::Problem(why) => Some(why),
    }
}

/// The folder the running program is in. Only a Windows program named as the zip names it is replaced.
fn install_folder() -> Result<PathBuf, String> {
    if !cfg!(windows) {
        return Err("Updates install in place only on Windows".to_string());
    }
    let exe = std::env::current_exe().map_err(|error| format!("The app's own file can't be found ({error})"))?;
    let named = exe
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case(PROGRAM));
    match exe.parent() {
        Some(folder) if named => Ok(folder.to_path_buf()),
        _ => Err(format!("The app isn't running as {PROGRAM}, so it can't replace itself")),
    }
}

/// Whether the app can close for the restart now. Servers that are running carry on by themselves; one that is
/// starting, stopping, updating or busy, or a queued command, would be cut off.
pub(crate) fn settled(states: impl IntoIterator<Item = State>, queued: usize, reverting: bool) -> Result<(), String> {
    if queued > 0 {
        return Err("commands are still waiting in the queue".to_string());
    }
    for state in states {
        match state {
            State::Stopped => {}
            State::Running if !reverting => {}
            State::Running => return Err("stop all local servers before reverting the Hub".into()),
            _ => return Err("a server is starting, stopping, updating or busy".into()),
        }
    }
    Ok(())
}

struct Job<'a> {
    folder: &'a Path,
    release: &'a Release,
    current: &'a str,
    /// Only an explicit confirmation in the version picker can authorize this exact older build.
    revert_to: Option<&'a str>,
    keys: &'a [ReleaseKey],
    cancel: &'a AtomicBool,
    /// Moves on to the checks; false when Cancel came first.
    to_verify: &'a dyn Fn() -> bool,
}

impl Job<'_> {
    fn accepts(&self, version: &str) -> bool {
        use crate::appupdate::{newer, FIRST_SWITCHABLE};
        match self.revert_to {
            None => newer(version, self.current),
            Some(target) => target == version && newer(self.current, version) && !newer(FIRST_SWITCHABLE, version),
        }
    }
}

/// Saves an asset to a path; the callback takes the bytes so far and says whether to go on.
type Fetch<'a> = dyn Fn(&Asset, &Path, &dyn Fn(u64) -> bool) -> Result<(), String> + 'a;

/// Every step up to a ready staging folder: the six checked files in `new\` and the new program copied as the
/// updater. Nothing in `folder` itself changes.
fn install(
    job: &Job,
    fetch: &Fetch,
    probe: &dyn Fn(&Path, &str) -> Result<(), String>,
    settled: &dyn Fn() -> Result<(), String>,
    report: &dyn Fn(Stage),
) -> Result<Prepared, String> {
    let version = &job.release.version;
    let package = job
        .release
        .package
        .as_ref()
        .ok_or("this release has no Windows download the app can install")?;
    if !job.accepts(version) {
        if job.revert_to.is_some() {
            return Err("The download does not match the selected earlier version".into());
        }
        return Err(format!("version {version} is not newer than this one ({})", job.current));
    }
    let wanted = [
        (&package.archive, format!("ark-server-hub-{version}.zip"), MAX_ARCHIVE),
        (&package.sums, SUMS.to_string(), MAX_SUMS),
        (&package.signature, SIGNATURE.to_string(), MAX_SIGNATURE),
    ];
    for (asset, name, limit) in &wanted {
        if asset.name != *name
            || !asset.url.starts_with("https://github.com/")
            || (job.revert_to.is_some() && !crate::appupdate::official_asset(asset, version))
        {
            return Err(format!("{} is not a download this version trusts", asset.name));
        }
        if asset.size > *limit {
            return Err(format!("{name} is larger than the app accepts"));
        }
        if asset.size == 0 {
            return Err(format!("{name} is empty. Check the release page for a complete download"));
        }
    }
    if job.cancel.load(Ordering::SeqCst) {
        return Err(CANCELLED.to_string());
    }
    let staging = job.folder.join(STAGING);
    match fs::symlink_metadata(&staging) {
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        _ => return Err("An earlier update hasn't been settled yet. Restart the app, then try again".into()),
    }
    if let Err(error) = fs::create_dir(&staging) {
        crate::engine::write_app_log("app", &format!("The app's folder can't be written to: {error}"));
        let advice = match error.kind() {
            ErrorKind::PermissionDenied => "Check your write permissions or move the Hub to a folder you can write to.",
            ErrorKind::NotFound => "Check that the app folder and its drive are still available.",
            ErrorKind::StorageFull => "Free up space on this drive and try again.",
            ErrorKind::AlreadyExists => "Another update may have started. Restart the app and try again.",
            _ => "Check the drive and try again. The app log has more details.",
        };
        return Err(format!("Couldn't create the update folder in {}. {advice}", job.folder.display()));
    }
    let staging_pin = pin_directory(&staging).inspect_err(|_| {
        // Leave a retry possible. Only remove the empty directory created above.
        let _ = fs::remove_dir(&staging);
    })?;
    let guard = match crate::updater::open_lock(&staging, true) {
        Ok(guard) => guard,
        Err(error) => {
            drop(staging_pin);
            let _ = fs::remove_dir(&staging);
            return Err(format!(
                "The update folder couldn't be locked ({error}). Restart the app and try again"
            ));
        }
    };
    let result = (|| {
        // Keep both directories in place as well as the files addressed through them.
        let mut pins = vec![staging_pin];
        crate::updater::check_install(job.folder)?;
        let total = download_size(job.release);
        let mut before = 0;
        for (asset, ..) in &wanted {
            if job.cancel.load(Ordering::SeqCst) {
                return Err(CANCELLED.to_string());
            }
            let path = staging.join(&asset.name);
            let going_on = |done| {
                report(Stage::Downloading {
                    done: before + done,
                    total,
                });
                !job.cancel.load(Ordering::SeqCst)
            };
            fetch(asset, &path, &going_on)?;
            let got = fs::metadata(&path)
                .map_err(|error| format!("{} wasn't saved ({error})", asset.name))?
                .len();
            if got != asset.size {
                return Err(format!("{} is {got} bytes, not the {} GitHub lists", asset.name, asset.size));
            }
            before += got;
        }
        if !(job.to_verify)() {
            return Err(CANCELLED.to_string());
        }
        let archive = staging.join(&package.archive.name);
        let downloads = [pin(&archive)?, pin(&staging.join(SUMS))?, pin(&staging.join(SIGNATURE))?];
        let verified = release_sig::verify(
            &archive,
            &staging.join(SUMS),
            &staging.join(SIGNATURE),
            job.keys,
            std::env::consts::ARCH,
        )?;
        if verified.version != *version || !job.accepts(&verified.version) {
            return Err(format!(
                "the download is signed as version {}, not the {version} offered",
                verified.version
            ));
        }
        let unpacked = staging.join(NEW);
        fs::create_dir(&unpacked).map_err(|error| format!("the download couldn't be unpacked ({error})"))?;
        pins.push(pin_directory(&unpacked)?);
        let digests = unpack(&archive, &unpacked)?;
        drop(downloads);
        for name in SHIPPED {
            pins.push(pin(&unpacked.join(name))?);
        }
        let expected = check_manifest(&unpacked, &package.archive.name, &verified.revision, &digests)?;
        probe(&unpacked.join(PROGRAM), version)?;
        report(Stage::Installing);
        settled().map_err(|why| format!("{why}, so it wasn't installed. Try again once it has finished"))?;
        for name in [package.archive.name.as_str(), SUMS, SIGNATURE] {
            fs::remove_file(staging.join(name)).map_err(|error| format!("{name} couldn't be removed ({error})"))?;
        }
        // The updater is the new program itself, run from here: checked and answered already, and never from the
        // install folder it replaces.
        let updater = staging.join(UPDATER);
        let copy = || -> std::io::Result<()> {
            let mut source = File::open(unpacked.join(PROGRAM))?;
            let mut target = File::create_new(&updater)?;
            std::io::copy(&mut source, &mut target)?;
            target.flush()
        };
        copy().map_err(|error| format!("the updater couldn't be made ready ({error})"))?;
        pins.push(pin(&updater)?);
        if release_sig::sha256_file(&updater)? != expected {
            return Err("the updater copy didn't match the verified program".into());
        }
        Ok(Prepared {
            folder: job.folder.to_path_buf(),
            manifest_sha256: digests[MANIFEST].clone(),
            documents: crate::updater::DOCUMENTS.map(|name| digests[name].clone()),
            lock: None,
            _pins: pins,
        })
    })();
    let why = match result {
        Ok(mut prepared) => {
            prepared.lock = Some(guard);
            return Ok(prepared);
        }
        Err(why) => why,
    };
    Err(match crate::updater::clean_staging(&staging, guard) {
        // Cancel may have arrived during a blocking network operation that timed out.
        Ok(()) if job.cancel.load(Ordering::SeqCst) => CANCELLED.to_string(),
        Ok(()) => why,
        Err(cleanup) => format!("{why}. Restart the app to finish clearing the download. {cleanup}"),
    })
}

/// On Windows deny both writing and renaming until the verified bytes have been used.
fn pin(path: &Path) -> Result<File, String> {
    crate::updater::ordinary_file(path)?;
    pin_path(path, false)
}

fn pin_directory(path: &Path) -> Result<File, String> {
    if !fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()) {
        return Err(format!("{} isn't an ordinary directory", path.display()));
    }
    pin_path(path, true)
}

fn check_handle(file: &File, directory: bool) -> std::io::Result<()> {
    let meta = file.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(std::io::Error::other("unexpected reparse point"));
        }
    }
    if (directory && !meta.is_dir()) || (!directory && !meta.is_file()) {
        return Err(std::io::Error::other("unexpected file type"));
    }
    Ok(())
}

fn pin_path(path: &Path, directory: bool) -> Result<File, String> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        let flags = FILE_FLAG_OPEN_REPARSE_POINT | if directory { FILE_FLAG_BACKUP_SEMANTICS } else { 0 };
        options.share_mode(FILE_SHARE_READ).custom_flags(flags);
    }
    options
        .open(path)
        .and_then(|file| {
            check_handle(&file, directory)?;
            Ok(file)
        })
        .map_err(|error| format!("{} couldn't be protected ({error})", path.display()))
}

/// The shipped file `name` is, if it is one: exactly as the zip names it, so no path, device, short name or other
/// spelling can stand in for one.
fn shipped_name(name: &str) -> Option<&'static str> {
    SHIPPED.into_iter().find(|shipped| *shipped == name)
}

/// Unpacks the zip into the pinned empty folder `to`. It must hold exactly the six shipped files, each an ordinary
/// file directly in the zip's one folder, and nothing else, not even an entry for that folder.
fn unpack(archive: &Path, to: &Path) -> Result<BTreeMap<&'static str, String>, String> {
    const FILE_TYPE: u32 = 0o170_000;
    const REGULAR: u32 = 0o100_000;
    let bad = |error: &dyn std::fmt::Display| format!("the download couldn't be unpacked ({error})");
    let file = File::open(archive).map_err(|error| bad(&error))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|error| bad(&error))?;
    if zip.len() > SHIPPED.len() {
        return Err("the download holds more files than an app release does".to_string());
    }
    // The zip library keeps one of two entries with the same name, so the zip's own count must match what it read.
    if zip.has_duplicate_names() || listed_entries(archive) != Some(zip.len()) {
        return Err("the download holds a file twice, or its list of files can't be read".to_string());
    }
    let (mut digests, mut total) = (BTreeMap::new(), 0u64);
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index).map_err(|error| bad(&error))?;
        let raw = entry.name().map_err(|error| bad(&error))?.into_owned();
        // A zip written without a file type, as Python's is, counts as ordinary files.
        let regular = entry.is_file() && entry.unix_mode().is_none_or(|mode| matches!(mode & FILE_TYPE, 0 | REGULAR));
        let name = raw
            .strip_prefix(ZIP_FOLDER)
            .and_then(shipped_name)
            .filter(|_| regular)
            .ok_or_else(|| format!("the download holds {raw}, which isn't a file of the app"))?;
        if digests.contains_key(name) {
            return Err(format!("the download holds {name} twice"));
        }
        let size = entry.size();
        total = total.saturating_add(size);
        if total > MAX_UNPACKED {
            return Err("the download unpacks to more than an app release does".to_string());
        }
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(to.join(name))
            .map_err(|error| bad(&error))?;
        // Read to its end, which is where the zip checks the file's CRC.
        let (copied, digest) = release_sig::copy_sha256((&mut entry).take(size + 1), &mut out).map_err(|error| bad(&error))?;
        // On disk, not just handed to Windows, or a power cut soon after the update leaves empty program files.
        out.sync_all().map_err(|error| bad(&error))?;
        if copied != size {
            return Err(format!("{name} in the download is damaged"));
        }
        digests.insert(name, digest);
    }
    if let Some(missing) = SHIPPED.into_iter().find(|wanted| !digests.contains_key(wanted)) {
        return Err(format!("the download has no {missing}, which every release has"));
    }
    Ok(digests)
}

/// How many entries the zip's end record says its central directory lists. The record is in the last 64 KiB plus its
/// own 22 bytes, as its comment is at most 64 KiB.
fn listed_entries(archive: &Path) -> Option<usize> {
    use std::io::{Seek, SeekFrom};
    const END: &[u8] = b"PK\x05\x06";
    let mut file = File::open(archive).ok()?;
    let length = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(65_535 + 22))).ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    for (at, record) in tail.windows(22).enumerate().rev() {
        if !record.starts_with(END) {
            continue;
        }
        let field = |i: usize| u16::from_le_bytes([record[i], record[i + 1]]);
        if at + 22 + usize::from(field(20)) != tail.len() {
            continue; // A signature inside the comment isn't an end record.
        }
        return (field(4) == 0 && field(6) == 0 && field(8) == field(10)).then(|| usize::from(field(10)));
    }
    None
}

/// The zip's own manifest names the zip and the two programs' digests (tools/package.py, `manifest`), so a zip with
/// a program from another build is refused even though the zip as a whole is signed.
fn check_manifest(unpacked: &Path, archive: &str, revision: &str, digests: &BTreeMap<&str, String>) -> Result<String, String> {
    let manifest = read_manifest(unpacked, &digests[MANIFEST])?;
    if manifest["package"].as_str() != Some(archive) {
        return Err(format!("the download's {MANIFEST} names another package"));
    }
    if manifest["revision"].as_str() != Some(revision) {
        return Err(format!("the download's {MANIFEST} doesn't match the signed revision"));
    }
    // Compare every pinned file with its stream from the verified ZIP. An edited
    // manifest and a matching replacement executable must never validate each other.
    for (&name, digest) in digests {
        if name != MANIFEST && release_sig::sha256_file(&unpacked.join(name))? != *digest {
            return Err(format!("{name} changed after extraction"));
        }
    }
    check_programs(&manifest, |name| Ok(digests[name].clone()))
}

fn read_manifest(unpacked: &Path, expected: &str) -> Result<serde_json::Value, String> {
    let refuse = |why: &str| format!("the download's {MANIFEST} {why}");
    let mut bytes = Vec::new();
    let (size, digest) = File::open(unpacked.join(MANIFEST))
        .and_then(|file| release_sig::copy_sha256(file.take(MAX_MANIFEST + 1), &mut bytes))
        .map_err(|error| refuse(&format!("can't be read ({error})")))?;
    if size > MAX_MANIFEST {
        return Err(refuse("is too large"));
    }
    if digest != expected {
        return Err(refuse("changed after verification"));
    }
    serde_json::from_slice(&bytes).map_err(|_| refuse("isn't a manifest"))
}

fn check_programs(manifest: &serde_json::Value, digest: impl Fn(&str) -> Result<String, String>) -> Result<String, String> {
    for (program, field) in [(PROGRAM, "program_sha256"), (CLI, "cli_sha256")] {
        if Some(digest(program)?.as_str()) != manifest[field].as_str() {
            return Err(format!("{MANIFEST} doesn't match its {program}"));
        }
    }
    Ok(manifest["program_sha256"].as_str().unwrap_or_default().to_string())
}

/// The updater receives the manifest digest from the process that verified the signature.
/// Keep the files read-only from the final check until launching the replacement.
pub(crate) fn verify_installed(folder: &Path, expected: &str, documents: Option<&[String; 3]>) -> Result<Vec<File>, String> {
    let pins = SHIPPED.into_iter().map(|name| pin(&folder.join(name))).collect::<Result<_, _>>()?;
    let manifest = read_manifest(folder, expected)?;
    check_programs(&manifest, |name| release_sig::sha256_file(&folder.join(name)))?;
    if let Some(documents) = documents {
        for (name, digest) in crate::updater::DOCUMENTS.into_iter().zip(documents) {
            if release_sig::sha256_file(&folder.join(name))? != *digest {
                return Err(format!("{name} changed after verification"));
            }
        }
    }
    Ok(pins)
}

/// Saves `asset` to `to`, which must not exist yet. GitHub sends the file from its download host after a redirect;
/// what arrives is trusted only once `release_sig::verify` has passed it.
fn download(asset: &Asset, to: &Path, going_on: &dyn Fn(u64) -> bool) -> Result<(), String> {
    download_with(asset, to, going_on, |url| {
        crate::net::download()
            .get(url)
            .header("User-Agent", "ark-server-hub")
            .header("Accept-Encoding", "identity")
            .config()
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_recv_response(Some(STALL))
            .timeout_per_read(Some(STALL))
            .build()
            .call()
    })
}

/// Never forward the request to arbitrary hosts or include a temporary signed URL in an error.
fn download_with(
    asset: &Asset,
    to: &Path,
    going_on: &dyn Fn(u64) -> bool,
    mut send: impl FnMut(&str) -> Result<ureq::http::Response<ureq::Body>, ureq::Error>,
) -> Result<(), String> {
    let mut url = asset.url.clone();
    let mut redirects = 0;
    let mut can_retry = true;
    let mut response = loop {
        if !going_on(0) {
            return Err(CANCELLED.into());
        }
        let uri = url.parse::<ureq::http::Uri>().ok();
        let allowed = uri.as_ref().is_some_and(|uri| {
            uri.scheme_str() == Some("https")
                && matches!(
                    uri.authority().map(|a| a.as_str()),
                    Some("github.com" | "release-assets.githubusercontent.com" | "objects.githubusercontent.com")
                )
        });
        if !allowed {
            return Err("GitHub's download went to an unexpected address. Check the release page".into());
        }
        let result = send(&url);
        let transient = match &result {
            Ok(response) => {
                matches!(response.status().as_u16(), 408 | 500 | 502 | 503 | 504) && !response.headers().contains_key("retry-after")
            }
            Err(e) => matches!(e, ureq::Error::ConnectionFailed | ureq::Error::Timeout(_) | ureq::Error::Io(_)),
        };
        if can_retry && transient {
            can_retry = false;
            drop(result);
            std::thread::sleep(PROGRESS_STEP);
            continue;
        }
        let response = result.map_err(|_| format!("{} couldn't be downloaded. Check your connection and try again", asset.name))?;
        match response.status().as_u16() {
            200 => break response,
            301 | 302 | 303 | 307 | 308 if redirects < 3 => {
                redirects += 1;
                url = response
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .ok_or("GitHub didn't provide a download address. Check the release page")?
                    .to_owned();
            }
            401 | 404 => return Err(format!("{} is no longer available. Check for updates again", asset.name)),
            403 | 429 => return Err("GitHub refused the download. Wait a few minutes and try again".into()),
            code => return Err(format!("GitHub returned HTTP {code} for {}. Try again later", asset.name)),
        }
    };
    if !going_on(0) {
        return Err(CANCELLED.into());
    }
    if response.body().content_length().is_some_and(|size| size != asset.size) {
        return Err(format!("The size of {} changed. Check for updates again", asset.name));
    }
    // One byte past the file, as ureq counts reaching its limit as an error even when the answer ends there.
    let mut body = response.body_mut().with_config().limit(asset.size + 1).reader();
    let saved = |error: std::io::Error| format!("{} couldn't be saved ({error})", asset.name);
    let mut file = OpenOptions::new().write(true).create_new(true).open(to).map_err(saved)?;
    let (mut buffer, mut done, mut told) = (vec![0; 64 * 1024], 0u64, Instant::now());
    loop {
        let read = body.read(&mut buffer).map_err(|_| {
            format!(
                "the download of {} stopped after {}. Check your connection and try again",
                asset.name,
                crate::process::format_bytes(done)
            )
        })?;
        if read == 0 {
            break;
        }
        if done + read as u64 > asset.size {
            return Err(format!("{} is larger than GitHub listed. Check for updates again", asset.name));
        }
        file.write_all(&buffer[..read]).map_err(saved)?;
        done += read as u64;
        if told.elapsed() >= PROGRESS_STEP {
            told = Instant::now();
            if !going_on(done) {
                return Err(CANCELLED.to_string());
            }
        }
    }
    if done != asset.size {
        return Err(format!("{} ended early. Check your connection and try again", asset.name));
    }
    file.flush().map_err(saved)?;
    if going_on(done) {
        Ok(())
    } else {
        Err(CANCELLED.to_string())
    }
}

/// Runs the new program with `--version` and no window, which proves it starts on this PC, ends cleanly and is the
/// version offered, before it is used.
fn probe(program: &Path, version: &str) -> Result<(), String> {
    let mut command = std::process::Command::new(program);
    command.arg("--version");
    probe_with(command, version, PROBE_WAIT)
}

fn probe_with(mut command: std::process::Command, version: &str, wait: Duration) -> Result<(), String> {
    use std::process::Stdio;
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("the new version doesn't start on this PC ({error})"))?;
    let until = Instant::now() + wait;
    // Read on its own thread, so the wait below is bounded even if the program never writes or ends.
    let out = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(out) = out {
            let _ = out.take(4096).read_to_string(&mut text);
        }
        text
    });
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(100)),
            _ => break None,
        }
    };
    if status.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    // Ended or killed, so its end of the pipe is closed and the reader finishes; it never outlives the probe.
    let said = reader.join().unwrap_or_default();
    let Some(status) = status else {
        return Err("the new version didn't answer when started".to_string());
    };
    if !status.success() {
        return Err(format!("the new version failed when started ({status})"));
    }
    if said.starts_with(&format!("ark-server-hub {version} ")) {
        Ok(())
    } else {
        Err(format!("the new program says it is {:?}, not version {version}", said.trim()))
    }
}

/// What the updater opens the app with again: a hidden window stays hidden, and the data folder and CPUs carry over.
/// `--after` names this copy, long gone by then, as the app gives back its CPUs only to a copy that followed another.
fn relaunch_args(background: bool, pid: u32, affinity: Vec<String>, root: Option<&Path>) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = vec!["--after".into(), pid.to_string().into()];
    args.extend(affinity.into_iter().map(Into::into));
    if background {
        args.push("--background".into());
    }
    if let Some(root) = root {
        args.extend([crate::roots::DATA_ROOT_ARG.into(), root.as_os_str().to_owned()]);
    }
    args
}

/// Starts the staged updater with this copy's process id and the arguments to reopen the app. It finds the install
/// folder from where it runs.
fn start_updater(prepared: &Prepared, reopen: &[std::ffi::OsString]) -> Result<(), String> {
    std::process::Command::new(prepared.folder.join(STAGING).join(UPDATER))
        .arg(APPLY_ARG)
        .arg(std::process::id().to_string())
        .arg(crate::updater::MANIFEST_ARG)
        .arg(&prepared.manifest_sha256)
        .arg(crate::updater::DOCUMENTS_ARG)
        .args(&prepared.documents)
        .args(reopen)
        .spawn()
        .map(drop)
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[cfg(windows)]
mod smoke;
