//! Opt-in exercises of the real network and executable. Neither uses the publisher's private keys.
use super::*;
use crate::paths::TestDir;
use std::process::Command;

#[test]
#[ignore = "Uses GitHub's public API and downloads a small signature through its release CDN"]
fn github_public_transport() {
    // A public project with semver tags, independent of the Hub's rollout or repository visibility.
    let release = crate::appupdate::check("jedisct1/minisign", false).unwrap().unwrap();
    assert!(release.page.starts_with("https://github.com/jedisct1/minisign/releases/"));
    assert!(release.package.is_none());
    let temp = TestDir::new("github-cdn");
    fs::create_dir(&*temp).unwrap();
    let asset = Asset {
        name: "minisign-2.0.1.tar.gz.minisig".into(),
        url: "https://github.com/jedisct1/minisign/releases/download/2.0.1/minisign-2.0.1.tar.gz.minisig".into(),
        size: 316,
    };
    let to = temp.join(&asset.name);
    download(&asset, &to, &|_| true).unwrap();
    let bytes = fs::read(to).unwrap();
    assert_eq!(bytes.len() as u64, asset.size);
    assert!(bytes.starts_with(b"untrusted comment:"));
}

#[test]
#[ignore = "Run cargo build first. Uses Windows DPAPI and the Python publisher dependencies."]
fn github_windows_upgrade() {
    let temp = TestDir::new("github-upgrade");
    fs::create_dir(&*temp).unwrap();
    let binaries = std::env::current_exe().unwrap().parent().unwrap().parent().unwrap().to_owned();
    let mut publisher = Command::new("python")
        .args(["-P", "tools/test_sign_release.py", "--smoke"])
        .arg(&*temp)
        .arg(&binaries)
        .spawn()
        .unwrap();
    let pid = publisher.id();
    assert!(publisher.wait().unwrap().success());
    let published = temp.join("prepared");
    let key = ReleaseKey::parse(
        "smoke",
        &fs::read_to_string(temp.join("public/ark-server-hub-release.pub")).unwrap(),
    )
    .unwrap();
    exercise_upgrade(&temp, &published, &binaries, &[key], pid);

    // A publisher can also test the actual signed draft after downloading it back from GitHub.
    // Never add the fixture key to the trust list for that second installation.
    if let Some(assets) = std::env::var_os("ARK_HUB_SIGNED_ASSETS") {
        let second = TestDir::new("github-signed-draft");
        fs::create_dir(&*second).unwrap();
        let built = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/current/release");
        let keys = release_sig::embedded_keys();
        assert!(keys.iter().all(|key| !key.test));
        exercise_upgrade(&second, Path::new(&assets), &built, &keys, pid);
    }
}

fn exercise_upgrade(temp: &Path, published: &Path, binaries: &Path, keys: &[ReleaseKey], pid: u32) {
    let version = env!("CARGO_PKG_VERSION");
    let project = crate::config::UPDATE_PROJECT;
    let assets: Vec<_> = fs::read_dir(published)
        .unwrap()
        .map(|f| {
            let f = f.unwrap();
            let name = f.file_name().into_string().unwrap();
            serde_json::json!({"name":name, "size":f.metadata().unwrap().len(), "state":"uploaded",
            "browser_download_url":format!("https://github.com/{project}/releases/download/v{version}/{name}")})
        })
        .collect();
    let releases = serde_json::json!([{"tag_name":format!("v{version}"), "draft":false, "prerelease":true, "assets":assets}]);
    assert!(crate::appupdate::find(&releases, "0.0.0", false, project).is_none());
    let release = crate::appupdate::find(&releases, "0.0.0", true, project).unwrap();
    let folder = temp.join("Installed Hub");
    fs::create_dir(&folder).unwrap();
    for name in SHIPPED {
        fs::write(folder.join(name), "previous").unwrap();
    }
    fs::write(folder.join("keep.txt"), "untouched").unwrap();
    let job = Job {
        folder: &folder,
        release: &release,
        current: "0.0.0",
        revert_to: None,
        keys,
        cancel: &AtomicBool::new(false),
        to_verify: &|| true,
    };
    let prepared = install(
        &job,
        &|asset, path, _| fs::copy(published.join(&asset.name), path).map(drop).map_err(|e| e.to_string()),
        &probe,
        &|| Ok(()),
        &|_| {},
    )
    .unwrap();
    apply_prepared(&folder, prepared, pid, version);
    for (installed, built) in [(PROGRAM, PROGRAM), (CLI, "ark-server-hubctl.exe")] {
        assert_eq!(
            release_sig::sha256_file(&folder.join(installed)).unwrap(),
            release_sig::sha256_file(&binaries.join(built)).unwrap()
        );
    }
    assert!(crate::appupdate::find(&releases, version, true, project).is_none());
}

#[test]
#[ignore = "Downloads and installs the signed Beta 2 Windows package into a disposable directory"]
fn github_windows_revert() {
    let target = crate::appupdate::FIRST_SWITCHABLE;
    let row = crate::appupdate::versions()
        .unwrap()
        .into_iter()
        .find(|r| r.release.version == target)
        .unwrap();
    let temp = TestDir::new("github-revert");
    let folder = temp.join("Installed Hub");
    fs::create_dir_all(&folder).unwrap();
    let binaries = std::env::current_exe().unwrap().parent().unwrap().parent().unwrap().to_owned();
    for name in SHIPPED {
        if name == PROGRAM || name == CLI {
            let built = if name == CLI { "ark-server-hubctl.exe" } else { name };
            fs::copy(binaries.join(built), folder.join(name)).unwrap();
        } else {
            fs::write(folder.join(name), "previous").unwrap();
        }
    }
    fs::write(folder.join("keep.txt"), "untouched").unwrap();
    let keys = release_sig::embedded_keys();
    assert!(keys.iter().all(|k| !k.test));
    let job = Job {
        folder: &folder,
        release: &row.release,
        current: env!("CARGO_PKG_VERSION"),
        revert_to: Some(target),
        keys: &keys,
        cancel: &AtomicBool::new(false),
        to_verify: &|| true,
    };
    let prepared = install(&job, &download, &probe, &|| Ok(()), &|_| {}).unwrap();
    let mut previous = Command::new(folder.join(PROGRAM)).arg("--version").spawn().unwrap();
    assert!(previous.wait().unwrap().success());
    apply_prepared(&folder, prepared, previous.id(), target);
}

fn apply_prepared(folder: &Path, mut prepared: Prepared, pid: u32, version: &str) {
    let staging = folder.join(STAGING);
    // A terminated process stands in for the closed Hub.
    let mut command = Command::new(staging.join(UPDATER));
    command
        .arg(APPLY_ARG)
        .arg(pid.to_string())
        .arg(crate::updater::MANIFEST_ARG)
        .arg(&prepared.manifest_sha256)
        .arg(crate::updater::DOCUMENTS_ARG)
        .args(&prepared.documents);
    let gui = std::env::var("ARK_HUB_UPGRADE_GUI").as_deref() == Ok("1");
    if gui {
        // A data root isolates files, but the real desktop still takes the machine-wide instance lock.
        for name in ["Local\\ArkServerHub", "Global\\ArkServerHubOnAnySession"] {
            assert!(!crate::process::lock_held(name), "Close the running Hub before the GUI smoke test");
        }
        let state = folder.parent().unwrap().join("Desktop settings");
        fs::create_dir(&state).unwrap();
        fs::write(state.join("config.json"), b"{}").unwrap();
        command
            .env("ARK_HUB_TEST_RUN", "1")
            .env("ARK_HUB_DATA_ROOT", &state)
            .env("APPDATA", &state)
            .env("LOCALAPPDATA", &state)
            .current_dir(&state)
            .args(relaunch_args(true, pid, Vec::new(), Some(&state)))
            .arg("--directx");
    } else {
        command.arg("--version").stdout(std::process::Stdio::piped());
    }
    drop(prepared.lock.take());
    let child = command.spawn().unwrap();
    drop(prepared);
    if gui {
        check_desktop(child, folder, &staging);
    } else {
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stdout).starts_with(&format!("ark-server-hub {version} ")),
            "{:?}",
            fs::read_to_string(staging.join("failed.txt"))
        );
        assert_eq!(crate::updater::settle(folder, &staging), Found::Finished(None));
    }
    assert!(!staging.exists());
    assert_eq!(fs::read_to_string(folder.join("keep.txt")).unwrap(), "untouched");
}

/// The updater launches the desktop itself. Even on a failed assertion only stop processes running
/// the exact executable from our fresh, private installation. A PID alone could have been reused.
struct DesktopRun {
    helper: std::process::Child,
    program: PathBuf,
}

impl DesktopRun {
    fn processes(&self) -> impl Iterator<Item = crate::process::Process> + '_ {
        crate::process::running_ids(&self.program)
            .into_iter()
            .filter_map(crate::process::Process::open)
            .filter(move |process| process.runs(&self.program) && process.alive())
    }
}

impl Drop for DesktopRun {
    fn drop(&mut self) {
        let _ = self.helper.kill();
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            let stopped = self.helper.try_wait().ok().flatten().is_some();
            let mut found = false;
            for process in self.processes() {
                found = true;
                process.kill();
            }
            if stopped && !found {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn check_desktop(helper: std::process::Child, folder: &Path, staging: &Path) {
    let mut run = DesktopRun {
        helper,
        program: folder.join(PROGRAM),
    };
    let name = crate::updater::ready_name(folder);
    let start = Instant::now();
    let mut ready = false;
    loop {
        ready |= crate::process::lock_held(&name);
        if let Ok(reason) = fs::read_to_string(staging.join("failed.txt")) {
            panic!("Update failed: {reason}");
        }
        if let Some(status) = run.helper.try_wait().unwrap() {
            assert!(status.success(), "Updater exited with {status}");
            assert!(ready, "The updater exited without a desktop readiness signal");
            if !staging.try_exists().unwrap() {
                assert!(run.processes().next().is_some(), "The relaunched desktop exited during startup");
                break;
            }
        }
        assert!(start.elapsed() < Duration::from_secs(150), "The desktop did not finish the update");
        std::thread::sleep(Duration::from_millis(50));
    }
}
