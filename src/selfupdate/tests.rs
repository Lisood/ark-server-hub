use super::*;
use crate::appupdate::Package;
use crate::release_sig::tests::{comment, sums_line, Signer};
use std::cell::Cell;
use std::sync::atomic::AtomicUsize;
use zip::write::SimpleFileOptions;

const OLD_VERSION: &str = "0.1.0";
const NEXT: &str = "0.2.0";
const ZIP: &str = "ark-server-hub-0.2.0.zip";

/// A temporary folder, removed when dropped.
struct Temp(PathBuf);

impl Temp {
    fn new(what: &str) -> Self {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "arkhub-selfupdate-{what}-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sha256(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The zip's MANIFEST.json, as tools/package.py writes it.
fn manifest(program: &str, cli: &str) -> String {
    format!(
        "{{\"package\": \"{ZIP}\", \"revision\": \"{}\", \"program_sha256\": \"{}\", \"cli_sha256\": \"{}\", \"source_files\": 1}}\n",
        comment(NEXT).split_once("revision:").unwrap().1,
        sha256(program.as_bytes()),
        sha256(cli.as_bytes())
    )
}

/// Every shipped file, each saying it is the new one, with a manifest that matches them.
fn shipped_files() -> Vec<(String, String)> {
    let new = |name: &str| format!("new {name}");
    let mut files: Vec<(String, String)> = SHIPPED
        .iter()
        .map(|name| {
            let text = if *name == MANIFEST {
                manifest(&new(PROGRAM), &new(CLI))
            } else {
                new(name)
            };
            (name.to_string(), text)
        })
        .collect();
    files.sort();
    files
}

fn zip_of(path: &Path, members: &[(String, String)]) {
    let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
    for (name, text) in members {
        zip.start_file(format!("{ZIP_FOLDER}{name}"), SimpleFileOptions::default()).unwrap();
        zip.write_all(text.as_bytes()).unwrap();
    }
    zip.finish().unwrap();
}

/// A published release: the signed zip, checksum list and signature, as GitHub would serve them.
struct Published {
    dir: Temp,
    release: Release,
}

impl Published {
    fn with_zip(signer: &Signer, write: impl FnOnce(&Path)) -> Self {
        let dir = Temp::new("published");
        write(&dir.0.join(ZIP));
        let sums = sums_line(&dir.0.join(ZIP));
        fs::write(dir.0.join(SUMS), &sums).unwrap();
        fs::write(dir.0.join(SIGNATURE), signer.sign(sums.as_bytes(), &comment(NEXT))).unwrap();
        let asset = |name: &str| Asset {
            name: name.to_string(),
            url: format!("https://github.com/me/hub/releases/download/v{NEXT}/{name}"),
            size: fs::metadata(dir.0.join(name)).unwrap().len(),
        };
        let release = Release {
            version: NEXT.into(),
            page: format!("https://github.com/me/hub/releases/tag/v{NEXT}"),
            notes: None,
            package: Some(Package {
                archive: asset(ZIP),
                sums: asset(SUMS),
                signature: asset(SIGNATURE),
            }),
        };
        Self { dir, release }
    }

    fn new(signer: &Signer, members: &[(String, String)]) -> Self {
        Self::with_zip(signer, |path| zip_of(path, members))
    }

    fn shipped(signer: &Signer) -> Self {
        Self::new(signer, &shipped_files())
    }

    /// Copies the file as published, counting each call, and stops when told to.
    fn fetch<'a>(&'a self, calls: &'a Cell<usize>) -> impl Fn(&Asset, &Path, &dyn Fn(u64) -> bool) -> Result<(), String> + 'a {
        move |asset, to, going_on| {
            calls.set(calls.get() + 1);
            let bytes = fs::read(self.dir.0.join(&asset.name)).unwrap();
            fs::write(to, &bytes).map_err(|e| e.to_string())?;
            if going_on(bytes.len() as u64) {
                Ok(())
            } else {
                Err(CANCELLED.to_string())
            }
        }
    }
}

/// An install folder with the old version of every shipped file.
fn installed() -> Temp {
    let folder = Temp::new("install");
    for name in SHIPPED {
        fs::write(folder.0.join(name), format!("old {name}")).unwrap();
    }
    folder
}

fn contents(folder: &Path) -> Vec<(String, String)> {
    let mut found: Vec<_> = fs::read_dir(folder)
        .unwrap()
        .flatten()
        .map(|entry| {
            let text = fs::read_to_string(entry.path()).unwrap_or_else(|_| "<folder>".into());
            (entry.file_name().to_string_lossy().into_owned(), text)
        })
        .collect();
    found.sort();
    found
}

fn run_with(
    folder: &Path,
    release: &Release,
    keys: &[ReleaseKey],
    cancel: &AtomicBool,
    fetch: &Fetch,
    probe: &dyn Fn(&Path, &str) -> Result<(), String>,
    settled: &dyn Fn() -> Result<(), String>,
) -> Result<(), String> {
    let to_verify = || !cancel.load(Ordering::SeqCst);
    let job = Job {
        folder,
        release,
        current: OLD_VERSION,
        revert_to: None,
        keys,
        cancel,
        to_verify: &to_verify,
    };
    install(&job, fetch, probe, settled, &|_| {}).map(drop)
}

fn run(
    folder: &Path,
    release: &Release,
    keys: &[ReleaseKey],
    fetch: &Fetch,
    probe: &dyn Fn(&Path, &str) -> Result<(), String>,
) -> Result<(), String> {
    run_with(folder, release, keys, &AtomicBool::new(false), fetch, probe, &|| Ok(()))
}

fn answers(_: &Path, _: &str) -> Result<(), String> {
    Ok(())
}

#[test]
fn reg_f4_a_signed_release_replaces_every_shipped_file_and_keeps_the_old_set() {
    let signer = Signer::new("k");
    let published = Published::shipped(&signer);
    let folder = installed();
    let before = contents(&folder.0);
    let calls = Cell::new(0);
    let probed = Cell::new(false);
    let probe = |program: &Path, version: &str| {
        // The new program answers from where it was unpacked.
        assert_eq!(fs::read_to_string(program).unwrap(), "new ark-server-hub.exe");
        assert_eq!(version, NEXT);
        probed.set(true);
        Ok(())
    };
    let keys = std::slice::from_ref(&signer.key);
    run(&folder.0, &published.release, keys, &published.fetch(&calls), &probe).unwrap();
    assert!(probed.get());
    assert_eq!(calls.get(), 3);
    // The app changes nothing beside itself: the six checked files and the updater wait in the staging folder.
    let staging = folder.0.join(STAGING);
    let mut beside = contents(&folder.0);
    beside.retain(|(name, _)| name != STAGING);
    assert_eq!(beside, before);
    assert_eq!(contents(&staging.join(crate::updater::NEW)), shipped_files());
    assert_eq!(
        contents(&staging),
        [
            (crate::updater::NEW.to_string(), "<folder>".to_string()),
            (UPDATER.to_string(), "new ark-server-hub.exe".to_string()),
            ("updater.lock".to_string(), String::new())
        ]
    );
    // The install waits for that update to be settled.
    let calls = Cell::new(0);
    let error = run(&folder.0, &published.release, keys, &published.fetch(&calls), &answers).unwrap_err();
    assert!(error.contains("hasn't been settled yet"), "{error}");
    assert_eq!(calls.get(), 0);
}

#[test]
fn reg_f4_start_up_runs_with_the_installer_unavailable_and_gates_the_install() {
    // An update stopped before its program was replaced: arkhub.exe new, the old set backed up.
    let folder = installed();
    let before = contents(&folder.0);
    let old = folder.0.join(STAGING).join("old");
    fs::create_dir_all(&old).unwrap();
    for name in SHIPPED {
        fs::copy(folder.0.join(name), old.join(name)).unwrap();
    }
    fs::write(folder.0.join(CLI), "new").unwrap();
    // A build without a production key still settles interrupted updates.
    let off = Installer::with_keys(Vec::new());
    assert!(!off.available());
    assert_eq!(off.settle_previous(Some(&folder.0)), Found::PutBack(None));
    assert_eq!(contents(&folder.0), before);

    // With a release key, an install waits for the pass, and is refused while the updater is at work.
    let signer = Signer::new("k");
    let published = Published::shipped(&signer);
    let on = Installer::with_keys(vec![signer.key.clone()]);
    let start = || on.start(published.release.clone(), None, || Ok(()), |_| {}, || {});
    if cfg!(windows) {
        assert!(start().unwrap_err().contains("still checking"));
        let busy = installed();
        fs::create_dir(busy.0.join(STAGING)).unwrap();
        let _held = crate::updater::open_lock(&busy.0.join(STAGING), true).unwrap();
        assert_eq!(on.settle_previous(Some(&busy.0)), Found::Busy);
        assert!(start().unwrap_err().contains("updater is still at work"));
        on.settle_previous(None);
        // Past the gate: refused only as this test program isn't ark-server-hub.exe.
        assert!(start().unwrap_err().contains("can't replace itself"));
    }
    assert_eq!(on.progress().stage, Stage::Idle, "nothing started");
}

#[test]
fn reg_f4_start_up_waits_quietly_for_the_updater_that_opened_it() {
    // A finished update: the program replaced, the backups and the updater's lock still there.
    let folder = installed();
    let staging = folder.0.join(STAGING);
    fs::create_dir_all(staging.join("old")).unwrap();
    for name in SHIPPED {
        fs::copy(folder.0.join(name), staging.join("old").join(name)).unwrap();
        fs::write(folder.0.join(name), format!("new {name}")).unwrap();
    }
    let installer = Installer::with_keys(Vec::new());
    // The updater that opened this copy lets go of its lock a moment later.
    let held = crate::updater::open_lock(&staging, true).unwrap();
    let ending = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        drop(held);
    });
    let found = installer.settle_once_free(Some(&folder.0), Duration::from_millis(100), 50);
    ending.join().unwrap();
    assert_eq!(found, Found::Finished(None), "settled in the same run, with nothing to report");
    assert!(!staging.exists());
    assert!(matches!(lock(&installer.inner).previous, Some(Ok(()))), "an install isn't held up");
    // Still held after every try: left for the next start, quietly.
    fs::create_dir(&staging).unwrap();
    let _held = crate::updater::open_lock(&staging, true).unwrap();
    let found = installer.settle_once_free(Some(&folder.0), Duration::from_millis(1), 3);
    assert_eq!(found, if cfg!(windows) { Found::Busy } else { Found::Cleared(None) });
}

#[test]
fn reg_f4_each_start_up_finding_says_what_it_should() {
    let failed = || Some("The update wasn't installed: why".to_string());
    for (found, said) in [
        (Found::Nothing, None),
        (Found::Busy, None),
        (Found::Cleared(None), None),
        (Found::Finished(None), None),
        (Found::Cleared(failed()), failed()),
        (Found::Finished(failed()), failed()),
        (
            Found::PutBack(None),
            Some("The update wasn't finished. Close and reopen the Hub to run the restored version.".into()),
        ),
        (
            Found::PutBack(failed()),
            Some("The update wasn't installed: why. Close and reopen the Hub to run the restored version.".into()),
        ),
        (
            Found::Problem("C:\\Hub\\x can't be read".into()),
            Some("C:\\Hub\\x can't be read".into()),
        ),
    ] {
        assert_eq!(told(found), said);
    }
}

#[test]
fn reg_f4_the_app_reopens_hidden_with_its_data_folder_and_cpus() {
    let affinity = vec!["--affinity".to_string(), "f0".to_string()];
    let root = Path::new(r"C:\a data root");
    let args = |background, root| {
        relaunch_args(background, 4242, affinity.clone(), root)
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
    };
    // Started after this copy, as any follow-on copy is, so it gives the CPUs back; hidden stays hidden; the data
    // folder it was given carries over.
    assert_eq!(
        args(true, Some(root)),
        [
            "--after",
            "4242",
            "--affinity",
            "f0",
            "--background",
            "--data-root",
            r"C:\a data root"
        ]
    );
    assert_eq!(args(false, None), ["--after", "4242", "--affinity", "f0"]);
}

#[test]
fn reg_f4_an_updater_that_cannot_start_changes_nothing() {
    let folder = installed();
    let before = contents(&folder.0);
    let installer = Installer::with_keys(Vec::new());
    installer.set_stage(NEXT, "", Stage::Installed);
    installer.set_installed(&folder.0);
    // A test run never starts a program, which stands in for an updater that can't be started.
    let error = installer.restart(false).unwrap_err();
    assert!(
        error.contains("the updater couldn't be started") && error.contains("Nothing was changed"),
        "{error}"
    );
    assert!(matches!(installer.progress().stage, Stage::Failed(_)));
    assert_eq!(contents(&folder.0), before);
    assert_eq!(installer.restart(false).unwrap_err(), "No update is waiting to be installed");
}

#[test]
fn reg_f4_an_unverified_or_tampered_download_changes_nothing() {
    let signer = Signer::new("k");
    let stranger = Signer::new("other");
    let folder = installed();
    let before = contents(&folder.0);
    let never = |_: &Path, _: &str| -> Result<(), String> { panic!("an unverified program must never run") };
    let published = Published::shipped(&signer);
    let calls = Cell::new(0);

    // Signed by a key this build doesn't trust.
    let error = run(
        &folder.0,
        &published.release,
        std::slice::from_ref(&stranger.key),
        &published.fetch(&calls),
        &never,
    )
    .unwrap_err();
    assert!(error.contains("does not trust"), "{error}");

    // The archive swapped for other bytes of the same size: its digest is wrong.
    let keys = std::slice::from_ref(&signer.key);
    let fetch = published.fetch(&calls);
    let tampered = |asset: &Asset, to: &Path, going_on: &dyn Fn(u64) -> bool| {
        fetch(asset, to, going_on)?;
        if asset.name == ZIP {
            let mut bytes = fs::read(to).unwrap();
            let last = bytes.len() - 1;
            bytes[last] ^= 1;
            fs::write(to, bytes).unwrap();
        }
        Ok(())
    };
    let error = run(&folder.0, &published.release, keys, &tampered, &never).unwrap_err();
    assert!(error.contains("incomplete or corrupt"), "{error}");

    // A checksum list changed after signing.
    let changed = |asset: &Asset, to: &Path, going_on: &dyn Fn(u64) -> bool| {
        fetch(asset, to, going_on)?;
        if asset.name == SUMS {
            let text = fs::read_to_string(to).unwrap();
            let flipped = if text.starts_with('0') { "1" } else { "0" };
            fs::write(to, format!("{flipped}{}", &text[1..])).unwrap();
        }
        Ok(())
    };
    let error = run(&folder.0, &published.release, keys, &changed, &never).unwrap_err();
    assert!(error.contains("does not match its signature"), "{error}");

    // A download that ends early, or is longer than GitHub listed.
    for cut in [true, false] {
        let sized = |asset: &Asset, to: &Path, going_on: &dyn Fn(u64) -> bool| {
            fetch(asset, to, going_on)?;
            let mut bytes = fs::read(to).unwrap();
            if cut {
                bytes.pop();
            } else {
                bytes.push(0);
            }
            fs::write(to, bytes).unwrap();
            Ok(())
        };
        let error = run(&folder.0, &published.release, keys, &sized, &never).unwrap_err();
        assert!(error.contains("not the") && error.contains("GitHub lists"), "{error}");
    }
    assert_eq!(contents(&folder.0), before, "nothing changed, and no staging folder is left");
}

#[test]
fn reverting_requires_the_exact_official_target_and_a_valid_signature() {
    let signer = Signer::new("k");
    let published = Published::shipped(&signer);
    let folder = installed();
    let calls = Cell::new(0);
    let fetch = published.fetch(&calls);
    let mut official = published.release.clone();
    let package = official.package.as_mut().unwrap();
    for asset in [&mut package.archive, &mut package.sums, &mut package.signature] {
        asset.url = asset.url.replace("me/hub", crate::config::UPDATE_PROJECT);
    }
    let mut job = Job {
        folder: &folder.0,
        release: &published.release,
        current: "0.3.0",
        revert_to: Some(NEXT),
        keys: &[],
        cancel: &AtomicBool::new(false),
        to_verify: &|| true,
    };
    let stage = |job: &Job| install(job, &fetch, &answers, &|| Ok(()), &|_| {});
    assert!(stage(&job).unwrap_err().contains("trusts"));
    job.release = &official;
    for selection in [None, Some("0.2.1"), Some("0.2.0+different")] {
        job.revert_to = selection;
        assert!(stage(&job).is_err());
    }
    job.revert_to = Some("0.1.0-beta.1");
    assert!(!job.accepts("0.1.0-beta.1"));
    job.revert_to = Some(NEXT);
    job.current = NEXT;
    assert!(stage(&job).is_err());
    assert_eq!(calls.get(), 0);
    job.current = "0.3.0";
    assert!(stage(&job).is_err());
    assert_eq!(calls.get(), 3);
    job.keys = std::slice::from_ref(&signer.key);
    stage(&job).unwrap();
    assert_eq!(calls.get(), 6);
}

#[test]
fn reg_f4_only_a_newer_github_release_is_downloaded_at_all() {
    let signer = Signer::new("k");
    let published = Published::shipped(&signer);
    let folder = installed();
    let keys = std::slice::from_ref(&signer.key);
    let calls = Cell::new(0);
    let fetch = published.fetch(&calls);
    for current in [NEXT, "0.3.0"] {
        let cancel = AtomicBool::new(false);
        let job = Job {
            folder: &folder.0,
            release: &published.release,
            current,
            revert_to: None,
            keys,
            cancel: &cancel,
            to_verify: &|| true,
        };
        let error = install(&job, &fetch, &answers, &|| Ok(()), &|_| {}).unwrap_err();
        assert!(error.contains("is not newer than this one"), "{error}");
    }
    let mut elsewhere = published.release.clone();
    elsewhere.package.as_mut().unwrap().archive.url = format!("https://evil.example/{ZIP}");
    assert!(run(&folder.0, &elsewhere, keys, &fetch, &answers)
        .unwrap_err()
        .contains("not a download this version trusts"));
    // Another file under the archive's place, such as the source zip.
    let mut source = published.release.clone();
    source.package.as_mut().unwrap().archive.name = "ark-server-hub-0.2.0-source.zip".into();
    assert!(run(&folder.0, &source, keys, &fetch, &answers)
        .unwrap_err()
        .contains("not a download this version trusts"));
    let mut huge = published.release.clone();
    huge.package.as_mut().unwrap().archive.size = MAX_ARCHIVE + 1;
    assert!(run(&folder.0, &huge, keys, &fetch, &answers)
        .unwrap_err()
        .contains("larger than the app accepts"));
    let mut bare = published.release.clone();
    bare.package = None;
    assert!(run(&folder.0, &bare, keys, &fetch, &answers)
        .unwrap_err()
        .contains("no Windows download"));
    assert_eq!(calls.get(), 0, "nothing was downloaded");
}

#[test]
fn reg_f4_a_folder_that_cant_be_written_stops_before_the_download() {
    let signer = Signer::new("k");
    let published = Published::shipped(&signer);
    let missing = Temp::new("gone");
    let folder = missing.0.join("not-there");
    let calls = Cell::new(0);
    let error = run(
        &folder,
        &published.release,
        std::slice::from_ref(&signer.key),
        &published.fetch(&calls),
        &answers,
    )
    .unwrap_err();
    // Said once, in plain words, with no error code.
    assert_eq!(
        error,
        format!(
            "Couldn't create the update folder in {}. Check that the app folder and its drive are still available.",
            folder.display()
        )
    );
    assert_eq!(calls.get(), 0);
}

#[test]
fn reg_f4_a_program_that_does_not_answer_is_never_swapped_in() {
    let signer = Signer::new("k");
    let published = Published::shipped(&signer);
    let folder = installed();
    let before = contents(&folder.0);
    let calls = Cell::new(0);
    let silent = |_: &Path, _: &str| Err("the new version didn't answer when started".to_string());
    let error = run(
        &folder.0,
        &published.release,
        std::slice::from_ref(&signer.key),
        &published.fetch(&calls),
        &silent,
    )
    .unwrap_err();
    assert!(error.contains("didn't answer"), "{error}");
    assert_eq!(contents(&folder.0), before, "and no updater is left behind");
}

/// A command that prints `said` and ends with `code`, with no window.
fn saying(said: &str, code: u8) -> std::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut command = std::process::Command::new("cmd");
        command.raw_arg(format!("/C echo {said}& exit /b {code}"));
        command
    }
    #[cfg(not(windows))]
    {
        let mut command = std::process::Command::new("sh");
        command.arg("-c").arg(format!("echo '{said}'; exit {code}"));
        command
    }
}

#[test]
fn reg_f4_the_probe_needs_the_right_version_and_a_clean_end() {
    let wait = Duration::from_secs(20);
    assert_eq!(probe_with(saying("ark-server-hub 0.2.0 abc x86_64", 0), NEXT, wait), Ok(()));
    let crashed = probe_with(saying("ark-server-hub 0.2.0 abc x86_64", 3), NEXT, wait).unwrap_err();
    assert!(crashed.contains("failed when started"), "{crashed}");
    let other = probe_with(saying("ark-server-hub 0.1.9 abc x86_64", 0), NEXT, wait).unwrap_err();
    assert!(other.contains("not version 0.2.0"), "{other}");
    let none = probe_with(std::process::Command::new("arkhub-selfupdate-no-such-program"), NEXT, wait).unwrap_err();
    assert!(none.contains("doesn't start on this PC"), "{none}");
}

#[test]
fn reg_f4_running_servers_do_not_hold_the_restart_but_busy_ones_do() {
    assert_eq!(settled([State::Running, State::Stopped, State::Running], 0, false), Ok(()));
    assert!(settled([State::Stopped, State::Running], 0, true).is_err());
    assert!(settled([State::Stopped], 0, true).is_ok());
    for busy in [State::Starting, State::Stopping, State::Updating, State::Installing, State::Busy] {
        assert!(settled([State::Running, busy], 0, false).is_err(), "{busy:?}");
    }
    assert!(settled([State::Running], 1, false).unwrap_err().contains("queue"));

    // Asked again before the update is made ready: a server that began updating meanwhile stops it.
    let signer = Signer::new("k");
    let published = Published::shipped(&signer);
    let folder = installed();
    let before = contents(&folder.0);
    let calls = Cell::new(0);
    let busy = || settled([State::Updating], 0, false);
    let keys = std::slice::from_ref(&signer.key);
    let error = run_with(
        &folder.0,
        &published.release,
        keys,
        &AtomicBool::new(false),
        &published.fetch(&calls),
        &answers,
        &busy,
    )
    .unwrap_err();
    assert!(error.contains("it wasn't installed"), "{error}");
    assert_eq!(contents(&folder.0), before);
}

#[test]
fn reg_f4_a_zip_with_anything_but_the_app_s_files_is_refused() {
    let signer = Signer::new("k");
    let folder = installed();
    let before = contents(&folder.0);
    let keys = std::slice::from_ref(&signer.key);
    // A name in LICENSE's place, so the zip still has six entries and reaches the check of each.
    let instead = |name: &str| {
        let mut files = shipped_files();
        files.iter_mut().find(|(n, _)| n == "LICENSE").unwrap().0 = name.to_string();
        files
    };
    let without = |gone: &str| {
        let mut files = shipped_files();
        files.retain(|(name, _)| name != gone);
        files
    };
    let other_cli = || {
        let mut files = shipped_files();
        files.iter_mut().find(|(name, _)| name == CLI).unwrap().1 = "another arkhub.exe".into();
        files
    };
    let extra = || {
        let mut files = shipped_files();
        files.push(("extra.txt".into(), "x".into()));
        files
    };
    for (members, refusal) in [
        (instead("../evil.exe"), "isn't a file of the app"),
        (instead("sub/evil.exe"), "isn't a file of the app"),
        (instead("C:evil.exe"), "isn't a file of the app"),
        (instead("arkhub.exe.old"), "isn't a file of the app"),
        (instead("CON.txt"), "isn't a file of the app"),
        (instead("ARKHUB~1.EXE"), "isn't a file of the app"),
        (instead("ARK-SERVER-HUB.EXE"), "isn't a file of the app"),
        (extra(), "more files than an app release"),
        (without(PROGRAM), "has no ark-server-hub.exe"),
        (without(CLI), "has no arkhub.exe"),
        (without("LICENSE"), "has no LICENSE"),
        (other_cli(), "doesn't match its arkhub.exe"),
    ] {
        let published = Published::new(&signer, &members);
        let calls = Cell::new(0);
        let error = run(&folder.0, &published.release, keys, &published.fetch(&calls), &answers).unwrap_err();
        assert!(error.contains(refusal), "{refusal}: {error}");
        assert_eq!(contents(&folder.0), before);
    }
    let written = |entries: &dyn Fn(&mut zip::ZipWriter<File>)| {
        Published::with_zip(&signer, |path| {
            let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
            for (name, text) in shipped_files().into_iter().filter(|(name, _)| name != "LICENSE") {
                zip.start_file(format!("{ZIP_FOLDER}{name}"), SimpleFileOptions::default()).unwrap();
                zip.write_all(text.as_bytes()).unwrap();
            }
            entries(&mut zip);
            zip.finish().unwrap();
        })
    };
    // Outside the zip's folder, a link instead of a file, and an entry for the folder itself, which the packager
    // never writes, each in LICENSE's place.
    let outside = written(&|zip| {
        zip.start_file("other/evil.exe", SimpleFileOptions::default()).unwrap();
        zip.write_all(b"x").unwrap();
    });
    let link = written(&|zip| {
        zip.add_symlink(
            format!("{ZIP_FOLDER}LICENSE"),
            "C:/Windows/notepad.exe",
            SimpleFileOptions::default(),
        )
        .unwrap();
    });
    let root = written(&|zip| zip.add_directory(ZIP_FOLDER, SimpleFileOptions::default()).unwrap());
    // A file listed twice: the zip writer won't, so a sixth entry's name is changed in the bytes.
    let twice = Published::with_zip(&signer, |path| {
        let mut files = without("LICENSE");
        files.push(("README.mE".into(), "x".into()));
        zip_of(path, &files);
        let bytes = fs::read(path).unwrap();
        let (from, to) = (b"ark-server-hub/README.mE", b"ark-server-hub/README.md");
        let mut out = Vec::with_capacity(bytes.len());
        let mut at = 0;
        while at < bytes.len() {
            if bytes[at..].starts_with(from) {
                out.extend_from_slice(to);
                at += from.len();
            } else {
                out.push(bytes[at]);
                at += 1;
            }
        }
        fs::write(path, out).unwrap();
    });
    for (published, refusal) in [
        (outside, "other/evil.exe, which isn't a file of the app"),
        (link, "LICENSE, which isn't a file of the app"),
        (root, "ark-server-hub/, which isn't a file of the app"),
        // The zip library alone would keep one of the two and say nothing.
        (twice, "holds a file twice"),
    ] {
        let calls = Cell::new(0);
        let error = run(&folder.0, &published.release, keys, &published.fetch(&calls), &answers).unwrap_err();
        assert!(error.contains(refusal), "{error}");
        assert_eq!(contents(&folder.0), before);
    }
}

#[test]
fn reg_f4_plain_names_refuse_devices_and_short_names() {
    for bad in [
        "CON",
        "con.txt",
        "Nul",
        "AUX.json",
        "COM1",
        "lpt9.dll",
        "CONOUT$",
        "ARKHUB~1.EXE",
        "a~9",
        "x.old",
        "..",
        "readme.md",
        "",
    ] {
        assert_eq!(shipped_name(bad), None, "{bad}");
    }
    for good in SHIPPED {
        assert_eq!(shipped_name(good), Some(good));
    }
}

#[test]
fn reg_f4_a_cancelled_download_leaves_nothing_behind() {
    let signer = Signer::new("k");
    let published = Published::shipped(&signer);
    let folder = installed();
    let before = contents(&folder.0);
    let calls = Cell::new(0);
    let cancel = AtomicBool::new(true);
    let keys = std::slice::from_ref(&signer.key);
    let error = run_with(
        &folder.0,
        &published.release,
        keys,
        &cancel,
        &published.fetch(&calls),
        &answers,
        &|| Ok(()),
    )
    .unwrap_err();
    assert_eq!(error, CANCELLED);
    assert_eq!(calls.get(), 0, "cancelled before the first network request");
    assert_eq!(contents(&folder.0), before, "nothing downloaded is left");
    // Only a download can be called off.
    let installer = Installer::with_keys(Vec::new());
    installer.set_stage(NEXT, "", Stage::Verifying);
    installer.cancel();
    assert!(!installer.cancel.load(Ordering::SeqCst));
    installer.set_stage(NEXT, "", Stage::Downloading { done: 0, total: 1 });
    installer.cancel();
    assert!(installer.cancel.load(Ordering::SeqCst));
}

#[test]
fn reg_f4_cancel_and_the_move_to_the_checks_cannot_both_win() {
    // Cancel first: the checks never start.
    let installer = Installer::with_keys(Vec::new());
    installer.set_stage(NEXT, "", Stage::Downloading { done: 1, total: 1 });
    installer.cancel();
    assert!(!installer.begin_verify());
    // The checks first: a later Cancel does nothing.
    let installer = Installer::with_keys(Vec::new());
    installer.set_stage(NEXT, "", Stage::Downloading { done: 1, total: 1 });
    assert!(installer.begin_verify());
    assert_eq!(installer.progress().stage, Stage::Verifying);
    installer.cancel();
    assert!(!installer.cancel.load(Ordering::SeqCst) && !installer.progress().cancelling);
}

#[test]
fn reg_f4_a_worker_that_panics_leaves_a_failure_to_read() {
    let installer = Installer::with_keys(Vec::new());
    installer.set_stage(NEXT, "", Stage::Downloading { done: 0, total: 1 });
    let woke = Arc::new(AtomicBool::new(false));
    let (state, wake) = (installer.inner.clone(), woke.clone());
    let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _unfinished = Unfinished {
            state,
            wake: Arc::new(move || wake.store(true, Ordering::SeqCst)),
            finished: false,
        };
        panic!("worker broke");
    }));
    assert!(ended.is_err());
    let Stage::Failed(why) = installer.progress().stage else {
        panic!("failed")
    };
    assert!(why.contains("stopped unexpectedly"), "{why}");
    assert!(woke.load(Ordering::SeqCst));
    // A worker that ended properly is left as it said.
    installer.set_stage(NEXT, "", Stage::Installed);
    drop(Unfinished {
        state: installer.inner.clone(),
        wake: Arc::new(|| {}),
        finished: false,
    });
    assert_eq!(installer.progress().stage, Stage::Installed);
}

#[test]
fn reg_f4_a_second_install_cannot_start_while_one_runs() {
    let signer = Signer::new("k");
    let published = Published::shipped(&signer);
    let installer = Installer::with_keys(vec![signer.key.clone()]);
    assert!(installer.claim(&published.release));
    assert_eq!(
        installer.progress().stage,
        Stage::Downloading {
            done: 0,
            total: download_size(&published.release)
        }
    );
    assert!(!installer.claim(&published.release), "one is downloading");
    for (stage, again) in [
        (Stage::Verifying, false),
        (Stage::Installing, false),
        (Stage::Installed, false),
        (Stage::Failed("x".into()), true),
    ] {
        lock(&installer.inner).progress.stage = stage.clone();
        assert_eq!(installer.claim(&published.release), again, "{stage:?}");
    }
    // A failure read and put away leaves the installer free.
    lock(&installer.inner).progress.stage = Stage::Failed("x".into());
    installer.dismiss();
    assert_eq!(installer.progress().stage, Stage::Idle);
    // Readiness alone never closes the window. Each explicit request is consumed once.
    lock(&installer.inner).progress.stage = Stage::Installed;
    assert!(!installer.take_restart());
    installer.ask_restart();
    assert!(installer.take_restart() && !installer.take_restart());
    installer.ask_restart();
    assert!(installer.take_restart());
}

#[test]
fn reg_f4_only_a_release_key_switches_the_install_on() {
    assert_eq!(
        Installer::default().available(),
        cfg!(windows) && release_sig::embedded_keys().iter().any(|key| !key.test)
    );
    let installer = Installer::with_keys(Vec::new());
    assert!(!installer.available());
    let signer = Signer::new("k");
    let published = Published::shipped(&signer);
    let error = installer
        .start(published.release.clone(), None, || Ok(()), |_| {}, || {})
        .unwrap_err();
    assert!(error.contains("release page"), "{error}");
    assert_eq!(installer.progress().stage, Stage::Idle, "nothing started");
    // A key marked as a test key is dropped however the installer is made.
    let mut test_key = signer.key.clone();
    test_key.test = true;
    assert!(!Installer::with_keys(vec![test_key]).available());
    // With a release key it would, on Windows.
    assert_eq!(Installer::with_keys(vec![signer.key.clone()]).available(), cfg!(windows));
}

#[test]
fn reg_f4_install_folder_is_refused_for_a_program_not_named_as_the_zip_names_it() {
    // The test binary is not ark-server-hub.exe, so it never replaces its own folder.
    assert!(install_folder().is_err());
}

#[test]
fn reg_f4_download_retries_once_and_follows_only_github_asset_redirects() {
    let folder = Temp::new("network");
    let file = folder.0.join(ZIP);
    let asset = Asset {
        name: ZIP.into(),
        url: format!("https://github.com/me/hub/releases/download/v{NEXT}/{ZIP}"),
        size: 3,
    };
    let cdn = "https://release-assets.githubusercontent.com/github-production-release-asset/x?token=secret";
    let mut calls = Vec::new();
    download_with(&asset, &file, &|_| true, |url| {
        calls.push(url.to_owned());
        let response = ureq::http::Response::builder();
        Ok(match calls.len() {
            1 => response.status(503).body(ureq::Body::builder().data("later")).unwrap(),
            2 => response
                .status(302)
                .header("location", cdn)
                .body(ureq::Body::builder().data(""))
                .unwrap(),
            3 => response.body(ureq::Body::builder().data("zip")).unwrap(),
            _ => panic!("unexpected request"),
        })
    })
    .unwrap();
    assert_eq!(calls, [asset.url.as_str(), asset.url.as_str(), cdn]);
    assert_eq!(fs::read(file).unwrap(), b"zip");

    for bad in [
        "http://github.com/secret",
        "https://github.com.evil.example/secret",
        "https://github.com@evil.example/secret",
        "https://127.0.0.1/secret",
    ] {
        let mut calls = 0;
        let error = download_with(&asset, &folder.0.join("bad"), &|_| true, |_| {
            calls += 1;
            Ok(ureq::http::Response::builder()
                .status(302)
                .header("location", bad)
                .body(ureq::Body::builder().data(""))
                .unwrap())
        })
        .unwrap_err();
        assert_eq!(calls, 1);
        assert!(!error.contains("secret"));
    }
}

#[test]
fn reg_f4_download_stops_on_cancellation_short_bodies_and_permanent_failures() {
    let folder = Temp::new("unavailable");
    let asset = Asset {
        name: ZIP.into(),
        url: format!("https://github.com/me/hub/releases/download/v{NEXT}/{ZIP}"),
        size: 3,
    };
    for (status, body) in [
        (200, "zz"),
        (200, "zzzz"),
        (206, "zip"),
        (404, "secret"),
        (429, "secret"),
        (503, "secret"),
    ] {
        let mut calls = 0;
        let path = folder.0.join(format!("{status}-{}", body.len()));
        let error = download_with(&asset, &path, &|_| true, |_| {
            calls += 1;
            Ok(ureq::http::Response::builder()
                .status(status)
                .header("retry-after", "300")
                .body(ureq::Body::builder().data(body))
                .unwrap())
        })
        .unwrap_err();
        assert_eq!(calls, 1);
        assert!(!error.contains("secret"));
    }
    let calls = Cell::new(0);
    let path = folder.0.join("cancelled");
    let result = download_with(&asset, &path, &|_| calls.get() == 0, |_| {
        calls.set(calls.get() + 1);
        Ok(ureq::http::Response::builder().body(ureq::Body::builder().data("zip")).unwrap())
    });
    assert_eq!(result, Err(CANCELLED.into()));
    assert!(!path.exists());
}

#[test]
fn reg_f4_the_signed_manifest_and_both_installed_executables_must_match() {
    let folder = Temp::new("manifest");
    let original = shipped_files();
    for (name, bytes) in &original {
        fs::write(folder.0.join(name), bytes).unwrap();
    }
    let expected = release_sig::sha256_file(&folder.0.join(MANIFEST)).unwrap();
    let digests = BTreeMap::from([(MANIFEST, expected.clone())]);
    assert!(check_manifest(&folder.0, ZIP, "wrong revision", &digests)
        .unwrap_err()
        .contains("signed revision"));
    let documents = crate::updater::DOCUMENTS.map(|name| release_sig::sha256_file(&folder.0.join(name)).unwrap());
    assert!(verify_installed(&folder.0, &expected, None).is_ok());
    assert!(verify_installed(&folder.0, &expected, Some(&documents)).is_ok());
    for name in SHIPPED {
        let path = folder.0.join(name);
        let original = fs::read_to_string(&path).unwrap();
        fs::write(&path, format!("{original} ")).unwrap();
        assert!(verify_installed(&folder.0, &expected, Some(&documents)).unwrap_err().contains(name));
        fs::write(path, original).unwrap();
    }
    fs::write(folder.0.join(MANIFEST), " ".repeat(MAX_MANIFEST as usize + 1)).unwrap();
    assert!(read_manifest(&folder.0, &expected).unwrap_err().contains("too large"));
}

#[test]
fn extracted_files_must_still_match_the_archive_before_the_probe() {
    let folder = Temp::new("unpacked");
    let archive = folder.0.join(ZIP);
    zip_of(&archive, &shipped_files());
    let unpacked = folder.0.join(NEW);
    fs::create_dir(&unpacked).unwrap();
    let digests = unpack(&archive, &unpacked).unwrap();
    let signed = comment(NEXT);
    let revision = signed.split_once("revision:").unwrap().1;
    let check = || check_manifest(&unpacked, ZIP, revision, &digests);
    assert!(check().is_ok());
    for name in SHIPPED {
        let path = unpacked.join(name);
        let original = fs::read(&path).unwrap();
        fs::write(&path, b"changed").unwrap();
        let error = check().unwrap_err();
        assert!(error.contains(name) && error.contains("changed after"), "{error}");
        fs::write(path, original).unwrap();
    }
    fs::write(unpacked.join(PROGRAM), "replacement").unwrap();
    fs::write(unpacked.join(MANIFEST), manifest("replacement", &format!("new {CLI}"))).unwrap();
    assert!(check().unwrap_err().contains("changed after verification"));
}

#[test]
fn zip_end_record_requires_one_disk_matching_counts_and_the_declared_comment() {
    let folder = Temp::new("end-record");
    let archive = folder.0.join(ZIP);
    zip_of(&archive, &shipped_files());
    let original = fs::read(&archive).unwrap();
    let end = original.len() - 22;
    for field in [4, 6, 8, 10, 20] {
        let mut bytes = original.clone();
        bytes[end + field] += 1;
        fs::write(&archive, bytes).unwrap();
        assert_eq!(listed_entries(&archive), None, "field at {field}");
    }
    let mut bytes = original;
    bytes.extend_from_slice(b"PK\x05\x06");
    fs::write(&archive, &bytes).unwrap();
    assert_eq!(listed_entries(&archive), None);
    bytes[end + 20] = 4;
    fs::write(&archive, bytes).unwrap();
    assert_eq!(listed_entries(&archive), Some(SHIPPED.len()));
}

#[test]
fn cancellation_reports_cleanup_failure_and_keeps_unrecognized_files() {
    let folder = installed();
    let signer = Signer::new("k");
    let published = Published::shipped(&signer);
    let cancel = AtomicBool::new(false);
    let unknown = folder.0.join(STAGING).join("personal.txt");
    let result = run_with(
        &folder.0,
        &published.release,
        std::slice::from_ref(&signer.key),
        &cancel,
        &|_, _, _| {
            fs::write(&unknown, b"keep").unwrap();
            cancel.store(true, Ordering::SeqCst);
            Err(CANCELLED.to_string())
        },
        &answers,
        &|| Ok(()),
    );
    let error = result.unwrap_err();
    assert!(error.contains("finish clearing") && error.contains("personal.txt"), "{error}");
    assert_eq!(fs::read(unknown).unwrap(), b"keep");
}

#[test]
fn failed_helper_start_clears_verified_staging_without_touching_the_install() {
    let folder = installed();
    let before = contents(&folder.0);
    let staging = folder.0.join(STAGING);
    fs::create_dir(&staging).unwrap();
    let installer = Installer::with_keys(Vec::new());
    installer.set_stage(NEXT, "", Stage::Installed);
    lock(&installer.inner).installed = Some(Prepared {
        folder: folder.0.clone(),
        manifest_sha256: sha256(b"fixture"),
        documents: Default::default(),
        lock: Some(crate::updater::open_lock(&staging, true).unwrap()),
        _pins: vec![pin_directory(&staging).unwrap()],
    });
    // No helper exists in this fixture.
    assert!(installer.restart(false).unwrap_err().contains("couldn't be started"));
    assert_eq!(contents(&folder.0), before);
}

#[test]
fn reg_f4_staging_is_protected_until_the_restart_handoff() {
    let folder = installed();
    let signer = Signer::new("k");
    let published = Published::shipped(&signer);
    let mut prepared = install(
        &Job {
            folder: &folder.0,
            release: &published.release,
            current: OLD_VERSION,
            revert_to: None,
            keys: std::slice::from_ref(&signer.key),
            cancel: &AtomicBool::new(false),
            to_verify: &|| true,
        },
        &published.fetch(&Cell::new(0)),
        &answers,
        &|| Ok(()),
        &|_| {},
    )
    .unwrap();
    let staging = folder.0.join(STAGING);
    if cfg!(windows) {
        assert_eq!(crate::updater::settle(&folder.0, &staging), Found::Busy);
        for path in [staging.join(UPDATER), staging.join(NEW).join(PROGRAM), staging.join(NEW).join(CLI)] {
            assert!(fs::write(path, "changed").is_err());
        }
    }
    drop(prepared.lock.take());
    if cfg!(windows) {
        // Simulate a competing Hub at the exact point between lock owners.
        assert_eq!(crate::updater::settle(&folder.0, &staging), Found::Busy);
        assert!(staging.join(UPDATER).exists());
        assert!(crate::updater::open_lock(&staging, false).is_ok());
    }
    assert!(verify_installed(&staging.join(NEW), &prepared.manifest_sha256, Some(&prepared.documents)).is_ok());
    drop(prepared);
    assert_eq!(crate::updater::settle(&folder.0, &staging), Found::Cleared(None));
}
