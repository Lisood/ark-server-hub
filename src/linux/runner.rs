//! The pinned game runner (LINUX_RELEASE_PLAN.md "Reproducible game runner"): GE-Proton, umu and the
//! Steam Linux Runtime it needs, each downloaded and checked against a recorded SHA-256, unpacked
//! into one immutable generation folder under the managed root, and only then used for new starts.
//! An archive that isn't in `PINNED`, or doesn't match its hash, is refused.
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{symlink, DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Where everything the game or SteamCMD touches lives on a system install.
pub const GAME_ROOT: &str = "/srv/ark-server-hub";

/// One archive of the pinned stack, by the publisher's URL and SHA-256.
pub struct Archive {
    pub url: &'static str,
    pub sha256: &'static str,
    /// The folder inside the generation it unpacks into.
    pub into: &'static str,
    /// Leading path parts to drop while unpacking.
    pub strip: u8,
}

/// The winning spike combination (wt/linux/evidence/20261201-0834-p5-spike/RESULT.md).
pub const GENERATION: &str = "ge-proton11-5_umu-1.4.4_steamrt4-4.0.20261110.268882";
pub const PINNED: [Archive; 3] = [
    Archive {
        url: "https://github.com/GloriousEggroll/proton-ge-custom/releases/download/GE-Proton11-5/GE-Proton11-5-x86_64.tar.gz",
        sha256: "de43c4b25f3c047db49b96c44d84759952c5a01332a68805a09e69f95dc38a75",
        into: "proton",
        strip: 1,
    },
    Archive {
        url: "https://github.com/Open-Wine-Components/umu-launcher/releases/download/1.4.4/umu-launcher-1.4.4-zipapp.tar",
        sha256: "eb590691841f7fad3fc3ad8fd5db4ccb87849fe7948e62b28ece7a4ee48cc851",
        into: "tools",
        strip: 0,
    },
    Archive {
        url: "https://repo.steampowered.com/steamrt4/images/4.0.20261110.268882/SteamLinuxRuntime_4.tar.xz",
        sha256: "44ac1a893aab6d8b602e08f36e857c1aaae268a7842731683b09db83dc627f24",
        into: "xdg/umu/steamrt4",
        strip: 1,
    },
];

/// Written last into a finished generation, so a folder without it was cut short.
pub const READY_MARK: &str = "generation.json";

// File bytes from umu/umu-run and SteamLinuxRuntime_4/_v2-entry-point in the SHA-256
// checked PINNED archives above. Refresh these with their archive pins, never from the cache.
const UMU_RUN_SHA256: &str = "d0005a58602041229cc467dab03dc0c0b9e8cce09a8145b16b7683244cf17804";
const ENTRY_SHA256: &str = "ab9beb61c7c614caeb53e70ea0f4a1736d18b71eacb907ab09832db53cf6e46d";

fn verify_launcher(path: &Path, size: u64, expected: &str) -> io::Result<()> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() != size || crate::hashing::sha256_of(&mut file.take(size + 1))?.0 != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "The game runner launcher {} does not match the verified release. Repair the runner before starting",
                path.display()
            ),
        ));
    }
    Ok(())
}

/// One immutable runner generation folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Generation {
    pub dir: PathBuf,
}

impl Generation {
    /// The pinned generation under `root` (normally `GAME_ROOT`), whether or not it is installed.
    pub fn pinned(root: &Path) -> Self {
        Self {
            dir: root.join("runners").join(GENERATION),
        }
    }

    pub fn name(&self) -> String {
        self.dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// Absolute `PROTONPATH`.
    pub fn proton(&self) -> PathBuf {
        self.dir.join("proton")
    }

    pub fn umu_run(&self) -> PathBuf {
        self.dir.join("tools").join("umu").join("umu-run")
    }

    /// The generation's own `XDG_DATA_HOME`, holding `umu/steamrt4`.
    pub fn xdg_data_home(&self) -> PathBuf {
        self.dir.join("xdg")
    }

    pub(super) fn verify_launchers(&self) -> io::Result<()> {
        let runtime = self.xdg_data_home().join("umu/steamrt4");
        let entry = runtime.join("_v2-entry-point");
        let umu = self.umu_run();
        let runners = self.dir.parent().ok_or_else(|| io::Error::other("Missing runner directory"))?;
        let pinned = fs::canonicalize(runners)?.join(GENERATION);
        if fs::canonicalize(&umu)? != pinned.join("tools/umu/umu-run")
            || fs::canonicalize(&entry)? != pinned.join("xdg/umu/steamrt4/_v2-entry-point")
            || fs::read_link(runtime.join("umu"))? != Path::new("_v2-entry-point")
        {
            return Err(io::Error::other(
                "The game runner launcher paths have changed. Repair the runner before starting",
            ));
        }
        verify_launcher(&umu, 419_388, UMU_RUN_SHA256)?;
        verify_launcher(&entry, 9_257, ENTRY_SHA256)
    }

    /// Whether it finished installing and still holds what a start needs.
    pub fn ready(&self) -> bool {
        self.dir.join(READY_MARK).is_file()
            && self.proton().join("proton").is_file()
            && self.umu_run().is_file()
            && self.xdg_data_home().join("umu/steamrt4/umu").is_file()
    }
}

/// Makes sure the pinned generation under `root` is installed, downloading, verifying and unpacking
/// what is missing, and returns it. Runs as the service account, off the supervisor thread.
pub fn ensure(root: &Path, cancel: &AtomicBool, log: &mut dyn FnMut(String)) -> io::Result<Generation> {
    ensure_with(root, cancel, log, &PINNED, |archive| {
        let response = crate::net::download()
            .get(archive.url)
            .call()
            .map_err(|error| io::Error::other(crate::net::plain_error(&error)))?;
        let (_, body) = response.into_parts();
        Ok(Box::new(body.into_with_config().limit(8 * 1024 * 1024 * 1024).reader()))
    })
}

struct Staging(PathBuf);

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn check_cancel(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "Game runner installation cancelled"));
    }
    Ok(())
}

fn clean_staging(runners: &Path) -> io::Result<()> {
    for entry in fs::read_dir(runners)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name.as_encoded_bytes().strip_prefix(b".installing-") else {
            continue;
        };
        if id.len() == 16 && id.iter().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b)) {
            let meta = entry.metadata()?;
            // SAFETY: geteuid has no preconditions.
            if meta.is_dir() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o7777 == 0o700 {
                fs::remove_dir_all(entry.path())?;
            }
        }
    }
    Ok(())
}

fn ensure_with(
    root: &Path,
    cancel: &AtomicBool,
    log: &mut dyn FnMut(String),
    archives: &[Archive],
    mut download: impl FnMut(&Archive) -> io::Result<Box<dyn Read>>,
) -> io::Result<Generation> {
    let runners = root.join("runners");
    fs::create_dir_all(&runners)?;
    let lock = File::open(&runners)?;
    // SAFETY: the directory descriptor is open and stays held until staging has been dropped.
    while unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == -1 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::WouldBlock && error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
        check_cancel(cancel)?;
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    clean_staging(&runners)?;
    let generation = Generation::pinned(root);
    if generation.ready() {
        return Ok(generation);
    }
    match generation.dir.symlink_metadata() {
        Ok(_) if generation.ready() => return Ok(generation),
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("Runner generation {} already exists and is incomplete", generation.dir.display()),
            ))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    check_cancel(cancel)?;
    let stage_dir = runners.join(format!(".installing-{}", crate::config::new_id()));
    fs::DirBuilder::new().mode(0o700).create(&stage_dir)?;
    let staging = Staging(stage_dir);
    let unpacked = Generation {
        dir: staging.0.join("generation"),
    };
    fs::DirBuilder::new().mode(0o700).create(&unpacked.dir)?;
    let saved = staging.0.join("download.tar");
    for archive in archives {
        check_cancel(cancel)?;
        log(format!("Downloading game runner archive {}", archive.url));
        let mut reader = download(archive).map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", archive.url)))?;
        verify_archive(archive, &mut reader, &saved, cancel)?;
        check_cancel(cancel)?;
        log(format!("Unpacking verified game runner archive {}", archive.url));
        let dest = unpacked.dir.join(archive.into);
        fs::create_dir_all(&dest)?;
        let result = std::process::Command::new("/usr/bin/tar")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .args(["-xf"])
            .arg(&saved)
            .arg("-C")
            .arg(&dest)
            .arg(format!("--strip-components={}", archive.strip))
            .arg("--no-same-owner")
            .output()?;
        if !result.status.success() {
            return Err(io::Error::other(format!(
                "Could not unpack {} ({}): {}",
                archive.url,
                result.status,
                String::from_utf8_lossy(&result.stderr).trim()
            )));
        }
        fs::remove_file(&saved)?;
    }
    fs::set_permissions(unpacked.umu_run(), fs::Permissions::from_mode(0o700))?;
    let runtime = unpacked.xdg_data_home().join("umu/steamrt4");
    if !unpacked.proton().join("proton").is_file() || !runtime.join("_v2-entry-point").is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Game runner archive is missing a launcher",
        ));
    }
    symlink("_v2-entry-point", runtime.join("umu"))?;
    let dir = File::open(&unpacked.dir)?;
    // SAFETY: the descriptor is open. Flush the extracted payload before writing the ready mark.
    if unsafe { libc::syncfs(dir.as_raw_fd()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    check_cancel(cancel)?;
    let marker = serde_json::json!({
        "generation": GENERATION,
        "archives": archives.iter().map(|a| serde_json::json!({"url": a.url, "sha256": a.sha256})).collect::<Vec<_>>(),
    });
    let mut file = File::create_new(unpacked.dir.join(READY_MARK))?;
    serde_json::to_writer_pretty(&mut file, &marker)?;
    file.sync_all()?;
    dir.sync_all()?;
    check_cancel(cancel)?;
    match crate::paths::rename_new(&unpacked.dir, &generation.dir) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && generation.ready() => {}
        result => result?,
    }
    log(format!("Game runner {} is ready", generation.name()));
    Ok(generation)
}

fn verify_archive(archive: &Archive, reader: &mut dyn Read, saved: &Path, cancel: &AtomicBool) -> io::Result<()> {
    let mut file = File::create_new(saved)?;
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer = vec![0; 64 * 1024];
    loop {
        check_cancel(cancel)?;
        let read = match reader.read(&mut buffer) {
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
        file.write_all(&buffer[..read])?;
    }
    let actual = crate::secure::to_hex(hash.finish().as_ref());
    if actual != archive.sha256 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("SHA-256 mismatch for {}: expected {}, got {actual}", archive.url, archive.sha256),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launcher_verification_refuses_changed_contents_and_redirected_files() {
        let root = crate::paths::TestDir::new("runner-launcher");
        fs::create_dir(&*root).unwrap();
        let launcher = root.join("launcher");
        let expected = crate::hashing::sha256_of(&mut "trusted".as_bytes()).unwrap().0;
        fs::write(&launcher, "trusted").unwrap();
        verify_launcher(&launcher, 7, &expected).unwrap();
        fs::write(&launcher, "changed").unwrap();
        assert!(verify_launcher(&launcher, 7, &expected).is_err());
        fs::remove_file(&launcher).unwrap();
        fs::write(root.join("copy"), "trusted").unwrap();
        symlink("copy", &launcher).unwrap();
        assert!(verify_launcher(&launcher, 7, &expected).is_err());
    }

    fn archive(root: &Path) -> PathBuf {
        let source = root.join("fixture");
        for name in ["proton/proton", "tools/umu/umu-run", "xdg/umu/steamrt4/_v2-entry-point"] {
            let path = source.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"#!/bin/sh\n").unwrap();
        }
        let archive = root.join("fixture.tar");
        assert!(std::process::Command::new("/usr/bin/tar")
            .arg("-cf")
            .arg(&archive)
            .arg("-C")
            .arg(root)
            .arg("fixture")
            .status()
            .unwrap()
            .success());
        archive
    }

    #[test]
    fn p5_runner_refuses_a_bad_hash_and_removes_staging() {
        let root = crate::paths::TestDir::new("p5-bad-hash");
        let fixture = archive(&root);
        let expected = "0000000000000000000000000000000000000000000000000000000000000000";
        let actual = crate::hashing::sha256_of(&mut File::open(&fixture).unwrap()).unwrap().0;
        let table = [Archive {
            url: "fixture://bad.tar",
            sha256: expected,
            into: "",
            strip: 1,
        }];
        let error = ensure_with(&root, &AtomicBool::new(false), &mut |_| {}, &table, |_| {
            Ok(Box::new(File::open(&fixture)?))
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains(table[0].url));
        assert!(error.to_string().contains(expected));
        assert!(error.to_string().contains(&actual));
        assert_eq!(fs::read_dir(root.join("runners")).unwrap().count(), 0);
    }

    #[test]
    fn p5_wa_ensure_removes_only_its_stale_extraction_directories() {
        let root = crate::paths::TestDir::new("p5-staging");
        let runners = root.join("runners");
        let stale = runners.join(".installing-1234567890abcdef");
        let other = runners.join(".installing-other");
        let decoy = runners.join(".installing-0123456789abcdef");
        let published = runners.join("previous-generation");
        for dir in [&stale, &other, &published] {
            fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).unwrap();
        }
        fs::write(stale.join("download.tar"), "partial").unwrap();
        symlink(&published, &decoy).unwrap();
        let expected = Generation::pinned(&root);
        for name in ["proton/proton", "tools/umu/umu-run", "xdg/umu/steamrt4/umu", READY_MARK] {
            let path = expected.dir.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "ready").unwrap();
        }
        assert_eq!(ensure(&root, &AtomicBool::new(false), &mut |_| {}).unwrap(), expected);
        assert!(!stale.exists());
        assert!(other.is_dir() && decoy.is_symlink() && published.is_dir());
    }

    #[test]
    fn p5_runner_publishes_with_the_mark_and_reuses_the_generation() {
        let root = crate::paths::TestDir::new("p5-ready");
        let fixture = archive(&root);
        let hash = crate::hashing::sha256_of(&mut File::open(&fixture).unwrap()).unwrap().0;
        let table = [Archive {
            url: "fixture://good.tar",
            sha256: Box::leak(hash.clone().into_boxed_str()),
            into: "",
            strip: 1,
        }];
        let expected = Generation::pinned(&root);
        let mut published = false;
        let generation = ensure_with(
            &root,
            &AtomicBool::new(false),
            &mut |line| {
                if line.ends_with("is ready") {
                    assert!(expected.ready());
                    published = true;
                } else {
                    assert!(!expected.dir.exists());
                }
            },
            &table,
            |_| Ok(Box::new(File::open(&fixture)?)),
        )
        .unwrap();
        assert!(published);
        assert_eq!(generation, expected);
        assert_eq!(
            fs::read_link(generation.xdg_data_home().join("umu/steamrt4/umu")).unwrap(),
            Path::new("_v2-entry-point")
        );
        assert_eq!(generation.umu_run().metadata().unwrap().permissions().mode() & 0o777, 0o700);
        assert!(fs::read_to_string(generation.dir.join(READY_MARK)).unwrap().contains(&hash));
        assert_eq!(fs::read_dir(root.join("runners")).unwrap().count(), 1);
        assert_eq!(
            ensure(&root, &AtomicBool::new(false), &mut |_| panic!("generation was already ready")).unwrap(),
            generation
        );
    }

    #[test]
    fn p5_runner_does_not_replace_an_unready_destination() {
        let root = crate::paths::TestDir::new("p5-existing");
        let generation = Generation::pinned(&root);
        std::fs::create_dir_all(&generation.dir).unwrap();
        let error = ensure(&root, &AtomicBool::new(false), &mut |_| panic!("unexpected download")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert!(generation.dir.is_dir());
        assert!(!generation.dir.join(READY_MARK).exists());
    }

    #[test]
    #[ignore = "downloads the pinned Linux runner to P5_NATIVE_ROOT as an unprivileged user"]
    fn p5_native_runner_download() {
        let root = PathBuf::from(std::env::var_os("P5_NATIVE_ROOT").expect("set P5_NATIVE_ROOT to an isolated directory"));
        let generation = ensure(&root, &AtomicBool::new(false), &mut |line| println!("{line}")).unwrap();
        assert!(generation.ready());
        println!("{}", fs::read_to_string(generation.dir.join(READY_MARK)).unwrap());
    }
}
