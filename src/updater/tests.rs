use super::*;
use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicUsize, Ordering};

/// A temporary folder, removed when dropped.
struct Temp(PathBuf);

impl Temp {
    fn new(what: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "arkhub-updater-{what}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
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

/// An install folder with the old six, and its staging folder with the new six, as the app leaves them.
struct Setup {
    install: Temp,
    staging: PathBuf,
}

impl Setup {
    fn new() -> Self {
        let install = Temp::new("install");
        let staging = install.0.join(STAGING);
        fs::create_dir_all(staging.join(NEW)).unwrap();
        for name in SHIPPED {
            fs::write(install.0.join(name), format!("old {name}")).unwrap();
            fs::write(staging.join(NEW).join(name), format!("new {name}")).unwrap();
        }
        fs::write(staging.join(UPDATER), "new ark-server-hub.exe").unwrap();
        Self { install, staging }
    }

    /// Runs the updater's steps with the app already closed.
    fn run(&self, open: &dyn Fn() -> Result<(), String>, faults: &Faults) -> Option<String> {
        swap_in(&self.install.0, &self.staging, &|| true, &|_| Ok(Vec::new()), &|_| open(), faults)
    }

    /// Every file beside the program but the staging folder, with its contents.
    fn files(&self) -> Vec<(String, String)> {
        let mut found: Vec<_> = fs::read_dir(&self.install.0)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name() != STAGING)
            .map(|entry| {
                let text = fs::read_to_string(entry.path()).unwrap_or_else(|_| "<folder>".into());
                (entry.file_name().to_string_lossy().into_owned(), text)
            })
            .collect();
        found.sort();
        found
    }

    fn failed(&self) -> Option<String> {
        read_failed(&self.staging).unwrap()
    }
}

/// The whole old set or the whole new set, byte for byte, with nothing else.
fn set(which: &str) -> Vec<(String, String)> {
    let mut set: Vec<_> = SHIPPED.iter().map(|n| (n.to_string(), format!("{which} {n}"))).collect();
    set.sort();
    set
}

fn none(_: &str, _: &str) -> Option<Fault> {
    None
}

#[test]
fn reg_f4_rejected_files_are_never_opened_even_if_rollback_is_blocked() {
    for name in ORDER {
        let setup = Setup::new();
        let message = swap_in(
            &setup.install.0,
            &setup.staging,
            &|| true,
            &|folder| {
                if folder == setup.install.0 {
                    Err("damaged after staging".into())
                } else {
                    Ok(Vec::new())
                }
            },
            &|_| panic!("a failed final check must prevent launch"),
            &|step, file| (step == "put back" && file == name).then_some(Fault::Fail),
        )
        .unwrap();
        assert!(message.contains("copy the files in"));
        assert!(setup.staging.join(OLD).is_dir());
        assert_eq!(settle(&setup.install.0, &setup.staging), Found::PutBack(Some(message)));
        assert_eq!(setup.files(), set("old"));
    }
}

#[test]
fn reg_f4_a_failed_final_check_rolls_back_before_opening_anything() {
    let setup = Setup::new();
    let opened = Cell::new(0);
    let why = swap_in(
        &setup.install.0,
        &setup.staging,
        &|| true,
        &|folder| {
            if folder != setup.install.0 {
                return Ok(Vec::new());
            }
            assert_eq!(setup.files(), set("new"));
            Err("the staged program changed".into())
        },
        &|updated| {
            assert!(!updated);
            assert_eq!(setup.files(), set("old"));
            opened.set(opened.get() + 1);
            Ok(())
        },
        &none,
    )
    .unwrap();
    assert_eq!(opened.get(), 1);
    assert!(why.contains("final check") && why.contains("previous version was put back"));
    assert_eq!(setup.files(), set("old"));
}

#[test]
fn reg_f4_unknown_files_in_an_update_folder_are_never_removed() {
    for parent in ["", NEW, OLD_PART] {
        let setup = Setup::new();
        let dir = setup.staging.join(parent);
        fs::create_dir_all(&dir).unwrap();
        let personal = dir.join("saved settings.txt");
        fs::write(&personal, "keep").unwrap();
        assert!(matches!(settle(&setup.install.0, &setup.staging), Found::Problem(_)));
        assert_eq!(fs::read_to_string(&personal).unwrap(), "keep");
        assert_eq!(setup.files(), set("old"));
    }
}

#[test]
fn rejected_staging_never_reaches_backup_or_replacement() {
    let setup = Setup::new();
    let why = swap_in(
        &setup.install.0,
        &setup.staging,
        &|| true,
        &|folder| {
            assert_eq!(folder, setup.staging.join(NEW));
            Err("modified after handoff".into())
        },
        &|updated| {
            assert!(!updated);
            assert_eq!(setup.files(), set("old"));
            Ok(())
        },
        &|_, _| panic!("must not change any files"),
    )
    .unwrap();
    assert!(why.contains("modified after handoff"));
    assert!(!setup.staging.join(OLD_PART).exists());
    assert!(!setup.staging.join(OLD).exists());
}

#[test]
fn unexpected_files_are_preserved_even_on_backup_or_rollback_failure() {
    let setup = Setup::new();
    let path = setup.staging.join(OLD_PART).join(CLI);
    let fault = |step: &str, name: &str| {
        if step == "backed up" && name == CLI {
            fs::write(&path, "keep").unwrap();
        }
        None
    };
    assert!(setup.run(&|| Ok(()), &fault).unwrap().contains("Nothing was changed"));
    assert_eq!(fs::read_to_string(path).unwrap(), "keep");
    assert_eq!(setup.files(), set("old"));

    let setup = Setup::new();
    let fault = |step: &str, name: &str| {
        if step == "replaced" && name == MANIFEST {
            fs::write(setup.staging.join(OLD).join("personal.txt"), "keep").unwrap();
            return Some(Fault::Fail);
        }
        None
    };
    assert!(setup.run(&|| Ok(()), &fault).unwrap().contains("previous version was put back"));
    assert!(matches!(settle(&setup.install.0, &setup.staging), Found::Problem(_)));
    assert_eq!(
        fs::read_to_string(setup.staging.join(OLD_DONE).join("personal.txt")).unwrap(),
        "keep"
    );
    assert_eq!(setup.files(), set("old"));
}

#[test]
fn reg_f4_the_updater_replaces_every_file_with_the_program_last() {
    let setup = Setup::new();
    let order = RefCell::new(Vec::new());
    let opened = Cell::new(0);
    let open = || {
        // The old set is backed up while the new one is opened.
        assert_eq!(
            fs::read_to_string(setup.staging.join(OLD).join(PROGRAM)).unwrap(),
            "old ark-server-hub.exe"
        );
        opened.set(opened.get() + 1);
        Ok(())
    };
    let record = |step: &str, name: &str| {
        if step == "replaced" {
            order.borrow_mut().push(name.to_string());
        }
        None
    };
    assert_eq!(setup.run(&open, &record), None);
    assert_eq!(*order.borrow(), ORDER.map(str::to_string), "the program last");
    assert_eq!(*order.borrow().last().unwrap(), PROGRAM);
    assert_eq!(setup.files(), set("new"));
    assert_eq!(opened.get(), 1);
    // The updater ends at once, leaving the backups; the new version's first start finds its program replaced and
    // removes the staging folder, so the next install isn't held up.
    assert_eq!(fs::read_dir(setup.staging.join(OLD)).unwrap().count(), SHIPPED.len());
    assert!(setup.failed().is_none());
    assert_eq!(settle(&setup.install.0, &setup.staging), Found::Finished(None));
    assert!(!setup.staging.exists());
    assert_eq!(setup.files(), set("new"));
}

#[test]
fn reg_f4_a_failed_swap_puts_every_file_back() {
    for name in ORDER {
        let setup = Setup::new();
        let opened = Cell::new(0);
        let open = || {
            opened.set(opened.get() + 1);
            Ok(())
        };
        let fault = |step: &str, at: &str| (step == "replaced" && at == name).then_some(Fault::Fail);
        let told = setup.run(&open, &fault).unwrap();
        assert!(
            told.contains(&format!("{name} couldn't be replaced")) && told.ends_with("The previous version was put back"),
            "{told}"
        );
        assert_eq!(setup.files(), set("old"), "{name}: the exact old set, nothing extra");
        assert_eq!(opened.get(), 1, "the old version is opened again");
        assert_eq!(setup.failed().as_deref(), Some(told.as_str()));
        assert_eq!(settle(&setup.install.0, &setup.staging), Found::Cleared(Some(told)));
        assert_eq!(setup.files(), set("old"));
    }
}

#[test]
fn reg_f4_a_failed_backup_changes_nothing() {
    for name in ORDER {
        let setup = Setup::new();
        let fault = |step: &str, at: &str| (step == "backed up" && at == name).then_some(Fault::Fail);
        let told = setup.run(&|| Ok(()), &fault).unwrap();
        assert!(
            told.contains(&format!("{name} couldn't be backed up")) && told.ends_with("Nothing was changed"),
            "{told}"
        );
        assert_eq!(setup.files(), set("old"));
        assert!(!setup.staging.join(OLD).exists());
    }
}

#[test]
#[cfg(windows)]
fn readiness_is_scoped_to_this_install_and_survives_launcher_handoff() {
    let setup = Setup::new();
    let here = ready_name(&setup.install.0);
    let _other = crate::process::hold_lock(&ready_name(&setup.staging)).unwrap();
    let ready = || crate::process::lock_held(&here);
    assert!(wait_for_window(ready, || None, Duration::ZERO).is_err());
    let mut flash = true;
    assert!(wait_for_window(|| std::mem::take(&mut flash), || None, Duration::ZERO).is_err());
    let mut successor = None;
    wait_for_window(
        ready,
        || {
            if successor.is_none() {
                successor = Some(crate::process::hold_lock(&here).unwrap());
            }
            None
        },
        Duration::from_secs(5),
    )
    .unwrap();
    assert!(ready());
    drop(successor);
    assert!(!ready());
}

#[test]
#[cfg(windows)]
fn startup_timeout_with_live_image_leaves_both_complete_sets_for_recovery() {
    let setup = Setup::new();
    let held = RefCell::new(None);
    let result = swap_in(
        &setup.install.0,
        &setup.staging,
        &|| true,
        &|_| Ok(Vec::new()),
        &|updated| {
            assert!(updated, "never relaunch a program that did not confirm readiness");
            held.replace(Some(in_use(&setup.install.0.join(PROGRAM))));
            wait_for_window(|| false, || None, Duration::ZERO)
        },
        &none,
    )
    .unwrap();
    assert!(result.contains("did not confirm startup"));
    assert_eq!(setup.files(), set("new"));
    for file in SHIPPED {
        assert_eq!(
            fs::read_to_string(setup.staging.join(OLD).join(file)).unwrap(),
            format!("old {file}")
        );
    }
    drop(held);
    assert_eq!(settle(&setup.install.0, &setup.staging), Found::PutBack(Some(result)));
    assert_eq!(setup.files(), set("old"));
}

#[test]
#[cfg(windows)]
fn an_exit_before_window_readiness_rolls_back_before_reopening() {
    for reason in [Some("the window crashed".to_owned()), None] {
        let setup = Setup::new();
        let opened = Cell::new(0);
        let result = swap_in(
            &setup.install.0,
            &setup.staging,
            &|| true,
            &|_| Ok(Vec::new()),
            &|updated| {
                opened.set(opened.get() + 1);
                if updated {
                    assert_eq!(setup.files(), set("new"));
                    assert!(setup.staging.join(VERIFYING).is_file());
                    wait_for_window(|| false, || reason.clone(), Duration::ZERO)
                } else {
                    assert_eq!(setup.files(), set("old"));
                    Ok(())
                }
            },
            &none,
        )
        .unwrap();
        assert!(result.contains(reason.as_deref().unwrap_or("did not confirm startup")));
        assert_eq!(opened.get(), 2);
        assert_eq!(settle(&setup.install.0, &setup.staging), Found::Cleared(Some(result)));
        assert_eq!(setup.files(), set("old"));
    }
}

#[test]
fn reg_f4_a_failed_restart_puts_the_old_set_back() {
    for why in ["it couldn't be started", "The system cannot find the file specified. (os error 2)"] {
        let setup = Setup::new();
        let before = setup.files();
        let opened = Cell::new(0);
        // The new version fails; the old one, put back, opens.
        let open = || {
            opened.set(opened.get() + 1);
            if opened.get() == 1 {
                Err(why.to_string())
            } else {
                Ok(())
            }
        };
        let told = setup.run(&open, &none).unwrap();
        assert_eq!(
            told,
            format!("The new version didn't start ({why}). The previous version was put back")
        );
        assert_eq!(setup.files(), before, "exactly as before");
        assert_eq!(opened.get(), 2);
    }
    // Nothing opens at all: the old set is back, and the person is told to open the app.
    let setup = Setup::new();
    let told = setup.run(&|| Err("no".into()), &none).unwrap();
    assert!(told.ends_with("open Ark Server Hub yourself"), "{told}");
    assert_eq!(setup.files(), set("old"));
}

#[test]
fn reg_f4_putting_back_that_fails_at_any_file_still_ends_whole() {
    for name in ORDER {
        let setup = Setup::new();
        let fault = |step: &str, at: &str| (step == "put back" && at == name).then_some(Fault::Fail);
        let told = setup.run(&|| Err("no".into()), &fault).unwrap();
        assert!(
            told.contains("copy the files in") && told.contains(&format!("{name} couldn't be put back")),
            "{told}"
        );
        // Until startup succeeds the recovery marker survives even a blocked rollback of the program itself.
        let found = settle(&setup.install.0, &setup.staging);
        assert_eq!(found, Found::PutBack(Some(told)), "{name}");
        assert_eq!(setup.files(), set("old"), "{name}");
    }
}

#[test]
fn reg_f4_an_updater_stopped_at_any_point_leaves_a_whole_set() {
    for step in ["backed up", "replaced", "put back"] {
        // The backup folder's one rename is a point too.
        for name in ORDER.into_iter().chain([OLD]) {
            let setup = Setup::new();
            let fault = |at_step: &str, at: &str| (at_step == step && at == name).then_some(Fault::Die);
            // The new version fails to open, so putting back is reached too.
            let open = || if step == "put back" { Err("no".to_string()) } else { Ok(()) };
            setup.run(&open, &fault);
            let found = settle(&setup.install.0, &setup.staging);
            let files = setup.files();
            assert!(files == set("old") || files == set("new"), "{step} {name}: {files:?}");
            assert!(!matches!(found, Found::Problem(_) | Found::Busy), "{step} {name}: {found:?}");
            assert!(!setup.staging.exists(), "{step} {name}");
        }
    }
}

#[test]
fn reg_f4_the_updater_checks_both_sets_before_changing_anything() {
    let refused = |change: &dyn Fn(&Setup)| {
        let setup = Setup::new();
        change(&setup);
        let before = setup.files();
        let opened = Cell::new(false);
        let told = setup
            .run(
                &|| {
                    opened.set(true);
                    Ok(())
                },
                &none,
            )
            .unwrap();
        assert!(
            told.starts_with("The update wasn't installed") && told.ends_with("Nothing was changed"),
            "{told}"
        );
        assert_eq!(setup.files(), before);
        assert!(opened.get(), "the old version is opened again");
        assert!(!setup.staging.join(OLD).exists());
    };
    // An original missing, an extra or a missing staged file, and a staged folder in a file's place.
    refused(&|s| fs::remove_file(s.install.0.join("LICENSE")).unwrap());
    refused(&|s| fs::write(s.staging.join(NEW).join("extra.txt"), "x").unwrap());
    refused(&|s| fs::remove_file(s.staging.join(NEW).join(CLI)).unwrap());
    refused(&|s| {
        fs::remove_file(s.staging.join(NEW).join(MANIFEST)).unwrap();
        fs::create_dir(s.staging.join(NEW).join(MANIFEST)).unwrap();
    });
    refused(&|s| fs::remove_dir_all(s.staging.join(NEW)).unwrap());

    // The app didn't close in time: nothing changes and nothing is opened, as it is still open.
    let setup = Setup::new();
    let told = swap_in(
        &setup.install.0,
        &setup.staging,
        &|| false,
        &|_| panic!("not verified"),
        &|_| panic!("not opened"),
        &none,
    )
    .unwrap();
    assert!(told.contains("didn't close within 3 minutes"), "{told}");
    assert_eq!(setup.files(), set("old"));
    // It waits far longer than a close takes.
    assert!(EXIT_WAIT >= crate::host_runtime::CLOSE_WRITE * 10);
}

#[test]
fn reg_f4_apply_update_is_read_with_what_reopens_the_app() {
    let args = |line: &[&str]| line.iter().map(OsString::from).collect::<Vec<_>>();
    let reopen = [
        "--after",
        "4242",
        "--affinity",
        "f0",
        "--background",
        "--data-root",
        r"C:\a data root",
    ];
    let hash = "a".repeat(64);
    let read = parse(&args(&[&[APPLY_ARG, "4242", MANIFEST_ARG, &hash][..], &reopen].concat())).unwrap();
    assert_eq!(read.manifest_sha256, hash);
    assert_eq!(read.pid, 4242);
    // Carried as given, `--after` too, so the reopened app gives its CPUs back as any follow-on copy does.
    assert_eq!(read.relaunch, args(&reopen));
    assert_eq!(read.documents, None);
    let with_documents = [
        &[APPLY_ARG, "4242", MANIFEST_ARG, &hash, DOCUMENTS_ARG, &hash, &hash, &hash][..],
        &reopen,
    ]
    .concat();
    let read = parse(&args(&with_documents)).unwrap();
    assert_eq!(read.documents, Some([hash.clone(), hash.clone(), hash.clone()]));
    assert_eq!(read.relaunch, args(&reopen));
    let reopened = crate::start::read_arguments(&reopen.map(str::to_string));
    assert_eq!((reopened.after, reopened.background), (Some(4242), true));
    assert_eq!(
        parse(&args(&[APPLY_ARG, "7", MANIFEST_ARG, &hash])).unwrap().relaunch,
        Vec::<OsString>::new()
    );
    for bad in [
        &["--after", "7"][..],
        &[APPLY_ARG, "soon", MANIFEST_ARG, &hash],
        &[APPLY_ARG, "7"],
        &[APPLY_ARG, "7", MANIFEST_ARG, "x"],
        &[APPLY_ARG, "7", MANIFEST_ARG, &hash, DOCUMENTS_ARG, &hash, &hash],
        &[APPLY_ARG, "7", MANIFEST_ARG, &hash, DOCUMENTS_ARG, &hash, "invalid", &hash],
        &[APPLY_ARG],
        &[],
    ] {
        assert_eq!(parse(&args(bad)), None, "{bad:?}");
    }
}

#[test]
fn reg_f4_the_updater_finds_its_folders_from_where_it_runs() {
    let hub = Path::new(r"C:\Hub");
    let exe = hub.join(STAGING).join(UPDATER);
    assert_eq!(locate(&exe), Some((hub.to_path_buf(), hub.join(STAGING))));
    // Run from anywhere else, or under another name, it does nothing.
    for elsewhere in [
        hub.join("other").join(UPDATER),
        hub.join(STAGING).join(PROGRAM),
        PathBuf::from(UPDATER),
    ] {
        assert_eq!(locate(&elsewhere), None, "{}", elsewhere.display());
    }
}

#[test]
fn reg_f4_an_app_that_never_closed_is_not_opened_a_second_time() {
    // Only "no such process" counts as ended: one this copy can't open isn't taken as gone.
    if cfg!(windows) {
        const SYSTEM: u32 = 4;
        assert!(!crate::process::wait_for(SYSTEM, Duration::ZERO));
        assert!(!crate::process::wait_for(std::process::id(), Duration::ZERO));
        assert!(crate::process::wait_for(0, Duration::ZERO), "no process has id 0");
    }
    // Without the lock: an app that closed is opened again and told; one that didn't is left alone.
    let setup = Setup::new();
    let lock = || Err(io::Error::other("held"));
    let opened = Cell::new(0);
    let open = |updated| {
        assert_eq!(updated, opened.get() == 1);
        opened.set(opened.get() + 1);
        Ok(())
    };
    assert_eq!(
        apply_update(
            &setup.install.0,
            &setup.staging,
            lock(),
            &|| false,
            &|_| Ok(Vec::new()),
            &open,
            &none
        ),
        None
    );
    assert_eq!(opened.get(), 0);
    let told = apply_update(
        &setup.install.0,
        &setup.staging,
        lock(),
        &|| true,
        &|_| Ok(Vec::new()),
        &open,
        &none,
    )
    .unwrap();
    assert!(told.contains("couldn't begin") && setup.failed().as_deref() == Some(told.as_str()));
    assert_eq!(opened.get(), 1);
    assert_eq!(setup.files(), set("old"));
    // With it, the steps run and the new version is opened.
    let setup = Setup::new();
    let locked = open_lock(&setup.staging, true);
    assert_eq!(
        apply_update(
            &setup.install.0,
            &setup.staging,
            locked,
            &|| true,
            &|_| Ok(Vec::new()),
            &open,
            &none
        ),
        None
    );
    assert_eq!((setup.files(), opened.get()), (set("new"), 2));
}

#[test]
fn reg_f4_a_backup_cut_short_is_never_taken_for_the_old_set() {
    // The updater's copies land in old.part, never in old, until the one rename: checked at a copy boundary, then
    // the updater is killed in the middle of the next copy, leaving a short file there.
    let setup = Setup::new();
    let part = setup.staging.join(OLD_PART);
    let fault = |step: &str, at: &str| {
        if step != "backed up" || at != MANIFEST {
            return None;
        }
        assert_eq!(fs::read_to_string(part.join(CLI)).unwrap(), "old arkhub.exe", "copied to old.part");
        assert!(!setup.staging.join(OLD).exists(), "nothing in old before the rename");
        fs::write(part.join(MANIFEST), "ol").unwrap();
        Some(Fault::Die)
    };
    assert_eq!(setup.run(&|| Ok(()), &fault), None);
    assert_eq!(settle(&setup.install.0, &setup.staging), Found::Cleared(None));
    assert_eq!(setup.files(), set("old"), "the short copy never reaches the install folder");
    assert!(!setup.staging.exists());
}

/// Runs `f` with `hook` called at each of `settle`'s named points.
fn hooked(hook: impl Fn(&str) -> Result<(), String> + 'static, f: impl FnOnce() -> Found) -> Found {
    STOP_AT.with(|at| *at.borrow_mut() = Some(Box::new(hook)));
    let found = f();
    STOP_AT.with(|at| *at.borrow_mut() = None);
    found
}

#[test]
fn reg_f4_start_up_reads_what_it_decides_on_only_once_the_updater_is_gone() {
    // A start finds the staging folder with no backups yet. Between its look at the lock and its look at the rest,
    // the updater publishes the backups, replaces arkhub.exe and dies: that is a set to put back, never "cleared".
    let setup = Setup::new();
    let (install, staging) = (setup.install.0.clone(), setup.staging.clone());
    let found = hooked(
        move |at| {
            if at == "lock free" {
                let old = staging.join(OLD);
                fs::create_dir(&old).unwrap();
                for name in SHIPPED {
                    fs::copy(install.join(name), old.join(name)).unwrap();
                }
                fs::rename(staging.join(NEW).join(CLI), install.join(CLI)).unwrap();
            }
            Ok(())
        },
        || settle(&setup.install.0, &setup.staging),
    );
    assert_eq!(found, Found::PutBack(None));
    assert_eq!(setup.files(), set("old"));
}

#[test]
fn reg_f4_a_committed_cleanup_cut_short_stays_the_new_set() {
    let setup = Setup::new();
    assert_eq!(setup.run(&|| Ok(()), &none), None);
    assert_eq!(setup.files(), set("new"));
    // The first start stops right after moving the backups out of the way, before anything is removed: the second
    // start still finds the new set.
    let stopped = |point: &'static str, setup: &Setup| {
        hooked(
            move |at| if at == point { Err("stopped".into()) } else { Ok(()) },
            || settle(&setup.install.0, &setup.staging),
        )
    };
    assert_eq!(stopped("retired", &setup), Found::Problem("stopped".into()));
    assert!(!setup.staging.join(OLD).exists() && setup.staging.join(OLD_DONE).exists());
    assert_eq!(settle(&setup.install.0, &setup.staging), Found::Cleared(None));
    assert_eq!(setup.files(), set("new"));
    assert!(!setup.staging.exists());
    #[cfg(windows)]
    {
        // A staging folder that can't be removed is reported, not taken as settled, and the next start finishes it.
        let setup = Setup::new();
        setup.run(&|| Ok(()), &none);
        // A pinned helper still owns the handoff. Recovery must leave the backups in place.
        let helper = in_use(&setup.staging.join(UPDATER));
        assert_eq!(settle(&setup.install.0, &setup.staging), Found::Busy);
        assert!(setup.staging.join(OLD).exists());
        drop(helper);
        // A scanner holding a different staged file can still interrupt cleanup after retirement.
        let checksums = setup.staging.join("SHA256SUMS.txt");
        fs::write(&checksums, "fixture").unwrap();
        let held = in_use(&checksums);
        assert!(matches!(settle(&setup.install.0, &setup.staging), Found::Problem(_)));
        drop(held);
        assert!(setup.staging.exists() && !setup.staging.join(OLD).exists());
        assert_eq!(settle(&setup.install.0, &setup.staging), Found::Cleared(None));
        assert_eq!(setup.files(), set("new"));
    }

    // A failed.txt beside a finished update is still shown, and not lost when tidying up fails too.
    let setup = Setup::new();
    setup.run(&|| Ok(()), &none);
    fs::write(setup.staging.join(FAILED), "said").unwrap();
    assert_eq!(stopped("retired", &setup), Found::Problem("said. stopped".into()));
    let setup = Setup::new();
    setup.run(&|| Ok(()), &none);
    fs::write(setup.staging.join(FAILED), "said").unwrap();
    assert_eq!(settle(&setup.install.0, &setup.staging), Found::Finished(Some("said".into())));
}

#[test]
fn reg_f4_undo_puts_back_only_the_files_it_replaced() {
    let setup = Setup::new();
    // Replacing stops at the manifest, so only arkhub.exe was replaced and only it goes back; LICENSE, never touched,
    // isn't read again, even when it can't be.
    let held: RefCell<Option<File>> = RefCell::new(None);
    let fault = |step: &str, at: &str| {
        // Once backed up, LICENSE becomes unreadable, as a file another program locks is.
        #[cfg(windows)]
        if step == "replaced" && at == CLI {
            use std::os::windows::fs::OpenOptionsExt;
            let lock = OpenOptions::new().read(true).share_mode(0).open(setup.install.0.join("LICENSE"));
            *held.borrow_mut() = Some(lock.unwrap());
        }
        (step == "replaced" && at == MANIFEST).then_some(Fault::Fail)
    };
    let told = setup.run(&|| Ok(()), &fault).unwrap();
    drop(held.take());
    assert!(told.ends_with("The previous version was put back"), "{told}");
    assert_eq!(setup.files(), set("old"));
    assert!(!setup.staging.join(OLD).exists());
}

/// Makes `link` lead to `target`: a junction on Windows, a symbolic link elsewhere.
fn link_dir(link: &Path, target: &Path) {
    #[cfg(windows)]
    {
        let made = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(link)
            .arg(target)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
    }
    #[cfg(not(windows))]
    std::os::unix::fs::symlink(target, link).unwrap();
}

#[test]
fn reg_f4_nothing_is_followed_out_through_a_link() {
    let elsewhere = Temp::new("elsewhere");
    for name in SHIPPED {
        fs::write(elsewhere.0.join(name), "not ours").unwrap();
    }
    let untouched = |setup: &Setup| {
        assert_eq!(fs::read_dir(&elsewhere.0).unwrap().count(), SHIPPED.len());
        assert_eq!(setup.files(), set("old"));
    };
    // The backups folder leads elsewhere: start-up stops, and names it.
    let setup = Setup::new();
    link_dir(&setup.staging.join(OLD), &elsewhere.0);
    let Found::Problem(why) = settle(&setup.install.0, &setup.staging) else {
        panic!("stopped")
    };
    assert!(why.contains("isn't a folder this app made"), "{why}");
    untouched(&setup);
    // So does the staging folder itself.
    let setup = Setup::new();
    fs::remove_dir_all(&setup.staging).unwrap();
    link_dir(&setup.staging, &elsewhere.0);
    assert!(matches!(settle(&setup.install.0, &setup.staging), Found::Problem(_)));
    untouched(&setup);
    // At start-up, with no backups and the new files' folder leading elsewhere: stopped, the staging folder kept.
    let setup = Setup::new();
    fs::remove_dir_all(setup.staging.join(NEW)).unwrap();
    link_dir(&setup.staging.join(NEW), &elsewhere.0);
    let Found::Problem(why) = settle(&setup.install.0, &setup.staging) else {
        panic!("stopped")
    };
    assert!(why.contains(NEW) && why.contains("isn't a folder this app made"), "{why}");
    assert!(setup.staging.exists());
    untouched(&setup);
    // The backups' folder leads elsewhere when the updater starts: it refuses before copying anything, and says where.
    let setup = Setup::new();
    link_dir(&setup.staging.join(OLD), &elsewhere.0);
    let told = setup.run(&|| Ok(()), &none).unwrap();
    assert!(
        told.contains(&setup.staging.join(OLD).display().to_string())
            && told.contains("isn't a folder this app made")
            && told.ends_with("Nothing was changed"),
        "{told}"
    );
    assert!(!setup.staging.join(OLD_PART).exists(), "nothing copied");
    untouched(&setup);
    // The new files' folder leads elsewhere: the updater changes nothing.
    let setup = Setup::new();
    fs::remove_dir_all(setup.staging.join(NEW)).unwrap();
    link_dir(&setup.staging.join(NEW), &elsewhere.0);
    let told = setup.run(&|| Ok(()), &none).unwrap();
    assert!(
        told.contains("isn't a folder this app made") && told.ends_with("Nothing was changed"),
        "{told}"
    );
    untouched(&setup);
}

#[test]
fn reg_f4_a_listing_that_cant_be_read_is_not_a_backup() {
    let folder = Path::new("old");
    assert_eq!(any_entry(std::iter::empty::<io::Result<()>>(), folder), Ok(false));
    assert_eq!(any_entry([Ok(())].into_iter(), folder), Ok(true));
    let error = any_entry([Err::<(), _>(io::Error::other("bad disk"))].into_iter(), folder).unwrap_err();
    assert!(error.contains("old can't be read") && error.contains("bad disk"), "{error}");
}

#[test]
fn reg_f4_start_up_row_no_staging_folder_touches_nothing() {
    let setup = Setup::new();
    fs::remove_dir_all(&setup.staging).unwrap();
    fs::write(setup.install.0.join("README.md.old"), "mine").unwrap();
    let before = setup.files();
    assert_eq!(settle(&setup.install.0, &setup.staging), Found::Nothing);
    assert_eq!(setup.files(), before);
    // A file of the staging folder's name isn't one this app made.
    fs::write(&setup.staging, "mine").unwrap();
    assert_eq!(settle(&setup.install.0, &setup.staging), Found::Nothing);
    assert_eq!(fs::read_to_string(&setup.staging).unwrap(), "mine");
}

#[test]
fn reg_f4_start_up_row_the_updater_at_work_is_left_alone() {
    let setup = Setup::new();
    let held = open_lock(&setup.staging, true).unwrap();
    if cfg!(windows) {
        assert_eq!(settle(&setup.install.0, &setup.staging), Found::Busy);
        assert!(setup.staging.join(NEW).exists());
    }
    drop(held);
    assert_eq!(settle(&setup.install.0, &setup.staging), Found::Cleared(None));
}

#[test]
fn reg_f4_start_up_row_staging_without_backups_is_cleared_and_says_why() {
    let setup = Setup::new();
    fs::write(
        setup.staging.join(FAILED),
        "The update wasn't installed: the app didn't close within 3 minutes. Nothing was changed",
    )
    .unwrap();
    fs::create_dir(setup.staging.join(OLD)).unwrap();
    let Found::Cleared(Some(told)) = settle(&setup.install.0, &setup.staging) else {
        panic!("cleared with its reason")
    };
    assert!(told.contains("didn't close"));
    assert!(!setup.staging.exists());
    assert_eq!(setup.files(), set("old"));
}

#[test]
fn reg_f4_start_up_row_backups_with_the_old_program_in_place_are_put_back() {
    // Stopped before the program was replaced: some companions new, the old program's backup the same as it.
    let setup = Setup::new();
    let old = setup.staging.join(OLD);
    fs::create_dir(&old).unwrap();
    for name in SHIPPED {
        fs::copy(setup.install.0.join(name), old.join(name)).unwrap();
    }
    for name in [CLI, MANIFEST] {
        fs::rename(setup.staging.join(NEW).join(name), setup.install.0.join(name)).unwrap();
    }
    assert_eq!(settle(&setup.install.0, &setup.staging), Found::PutBack(None));
    assert_eq!(setup.files(), set("old"));
    assert!(!setup.staging.exists());

    // An undo that had already put the program back: its backup is gone.
    let setup = Setup::new();
    let old = setup.staging.join(OLD);
    fs::create_dir(&old).unwrap();
    for name in [CLI, "LICENSE"] {
        fs::copy(setup.install.0.join(name), old.join(name)).unwrap();
        fs::write(setup.install.0.join(name), format!("new {name}")).unwrap();
    }
    assert_eq!(settle(&setup.install.0, &setup.staging), Found::PutBack(None));
    assert_eq!(setup.files(), set("old"));
}

#[test]
fn reg_f4_missing_install_files_never_retire_the_only_good_backup() {
    let setup = Setup::new();
    assert_eq!(setup.run(&|| Ok(()), &none), None);
    fs::remove_file(setup.install.0.join(CLI)).unwrap();
    assert!(matches!(settle(&setup.install.0, &setup.staging), Found::Problem(_)));
    assert!(setup.staging.join(OLD).join(CLI).exists());
    fs::remove_file(setup.install.0.join(PROGRAM)).unwrap();
    assert_eq!(settle(&setup.install.0, &setup.staging), Found::PutBack(None));
    assert_eq!(setup.files(), set("old"));
}

#[test]
fn reg_f4_start_up_row_a_replaced_program_means_installed() {
    let setup = Setup::new();
    let old = setup.staging.join(OLD);
    fs::create_dir(&old).unwrap();
    for name in SHIPPED {
        fs::copy(setup.install.0.join(name), old.join(name)).unwrap();
        fs::rename(setup.staging.join(NEW).join(name), setup.install.0.join(name)).unwrap();
    }
    assert_eq!(settle(&setup.install.0, &setup.staging), Found::Finished(None));
    assert_eq!(setup.files(), set("new"));
    assert!(!setup.staging.exists());
}

/// Holds `path` open the way Windows holds a running program's file: it can be read, but not written, replaced or
/// deleted meanwhile.
#[cfg(windows)]
fn in_use(path: &Path) -> File {
    held_sharing(path, READ)
}

#[cfg(windows)]
const READ: u32 = 1;
#[cfg(windows)]
const READ_AND_WRITE: u32 = 1 | 2;

/// Holds `path` open sharing only `share`: without delete sharing, nothing can be renamed over it.
#[cfg(windows)]
fn held_sharing(path: &Path, share: u32) -> File {
    use std::os::windows::fs::OpenOptionsExt;
    OpenOptions::new().read(true).share_mode(share).open(path).unwrap()
}

/// Windows can hold the old program for a moment after it closed, and a virus scanner may read any of the six.
#[cfg(windows)]
#[test]
fn a_file_held_for_a_moment_is_still_replaced() {
    for name in [CLI, PROGRAM] {
        let setup = Setup::new();
        let held_file = in_use(&setup.install.0.join(name));
        let reader = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(700));
            drop(held_file);
        });
        assert_eq!(setup.run(&|| Ok(()), &none), None, "{name}");
        reader.join().unwrap();
        assert_eq!(setup.files(), set("new"), "{name}");
    }
}

#[test]
fn reg_f4_a_file_in_use_is_never_needed_to_put_the_old_set_back() {
    // A CLI session runs arkhub.exe, or a reader has it open allowing writes but not deletion: either way it can't
    // be replaced, the app sees that before it closes, and if the updater meets it anyway nothing changes.
    #[cfg(windows)]
    for share in [READ, READ_AND_WRITE] {
        let setup = Setup::new();
        let held_file = held_sharing(&setup.install.0.join(CLI), share);
        let opened = Cell::new(0);
        let open = || {
            opened.set(opened.get() + 1);
            Ok(())
        };
        // Seen before anything closes, so the app can say so instead of restarting.
        assert_eq!(
            held(&setup.install.0).as_deref(),
            Some("arkhub.exe is in use. Close any arkhub command or MCP session")
        );
        let told = setup.run(&open, &none).unwrap();
        drop(held_file);
        assert_eq!(held(&setup.install.0), None);
        // Said in plain words, with no error code.
        assert!(
            told.contains("arkhub.exe is in use. Close any arkhub command or MCP session, then install it again")
                && !told.contains("os error")
                && told.ends_with("The previous version was put back"),
            "{told}"
        );
        assert_eq!(setup.files(), set("old"), "share {share}");
        assert_eq!(opened.get(), 1);
        // The app's own program is left out: it is replaced only once the app has closed.
        let own = in_use(&setup.install.0.join(PROGRAM));
        assert_eq!(held(&setup.install.0), None);
        drop(own);
    }
    #[cfg(windows)]
    {
        // At start-up the app's own program is in use: a set stopped before it was replaced is still put back.
        let setup = Setup::new();
        let old = setup.staging.join(OLD);
        fs::create_dir(&old).unwrap();
        for name in SHIPPED {
            fs::copy(setup.install.0.join(name), old.join(name)).unwrap();
        }
        fs::rename(setup.staging.join(NEW).join(CLI), setup.install.0.join(CLI)).unwrap();
        let held = in_use(&setup.install.0.join(PROGRAM));
        assert_eq!(settle(&setup.install.0, &setup.staging), Found::PutBack(None));
        drop(held);
        assert_eq!(setup.files(), set("old"));

        // A staging folder that can't be removed is reported, not taken as settled.
        let setup = Setup::new();
        let held = in_use(&setup.staging.join(NEW).join(CLI));
        assert!(matches!(settle(&setup.install.0, &setup.staging), Found::Problem(_)));
        drop(held);
        assert!(setup.staging.exists());
    }
}

#[test]
fn reg_f4_start_up_stops_at_a_file_it_cannot_put_back() {
    let setup = Setup::new();
    let old = setup.staging.join(OLD);
    fs::create_dir(&old).unwrap();
    fs::copy(setup.install.0.join("LICENSE"), old.join("LICENSE")).unwrap();
    // A folder in LICENSE's place, which a file can't be renamed over.
    fs::remove_file(setup.install.0.join("LICENSE")).unwrap();
    fs::create_dir_all(setup.install.0.join("LICENSE").join("held")).unwrap();
    let Found::Problem(why) = settle(&setup.install.0, &setup.staging) else {
        panic!("reported")
    };
    assert!(why.contains("couldn't be put back") && why.contains("LICENSE"), "{why}");
    assert!(old.join("LICENSE").exists() && setup.staging.exists(), "everything kept");

    // A backup that can't be read stops it before any backup is used up, even ones that match what is installed.
    #[cfg(windows)]
    {
        let setup = Setup::new();
        let old = setup.staging.join(OLD);
        fs::create_dir(&old).unwrap();
        for name in SHIPPED {
            fs::copy(setup.install.0.join(name), old.join(name)).unwrap();
        }
        let locked = held_sharing(&old.join("LICENSE"), 0);
        let Found::Problem(why) = settle(&setup.install.0, &setup.staging) else {
            panic!("reported")
        };
        drop(locked);
        assert!(why.contains("LICENSE"), "{why}");
        assert_eq!(fs::read_dir(&old).unwrap().count(), SHIPPED.len(), "no backup used up");
        assert_eq!(setup.files(), set("old"));

        // The same when the installed LICENSE is missing: its backup is still read before any other is used up.
        fs::remove_file(setup.install.0.join("LICENSE")).unwrap();
        let locked = held_sharing(&old.join("LICENSE"), 0);
        let found = settle(&setup.install.0, &setup.staging);
        drop(locked);
        assert!(matches!(found, Found::Problem(_)), "{found:?}");
        assert_eq!(fs::read_dir(&old).unwrap().count(), SHIPPED.len(), "no backup used up");

        // A read-only updater helper must report a problem instead of staying Found::Busy forever.
        let setup = Setup::new();
        let helper = setup.staging.join(UPDATER);
        fs::write(&helper, b"helper").unwrap();
        let mut perms = fs::metadata(&helper).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&helper, perms).unwrap();
        let found = settle(&setup.install.0, &setup.staging);
        #[allow(clippy::permissions_set_readonly_false)]
        {
            let mut perms = fs::metadata(&helper).unwrap().permissions();
            perms.set_readonly(false);
            let _ = fs::set_permissions(&helper, perms);
        }
        assert!(
            matches!(found, Found::Problem(ref why) if why.contains("read-only")),
            "expected Found::Problem for read-only updater helper, got {found:?}"
        );

        // If the updater died while VERIFYING existed after swapping PROGRAM in, Windows maps the running new .exe;
        // rollback must move the running image aside so the previous version is restored and cleaned up next start.
        let setup = Setup::new();
        let old = setup.staging.join(OLD);
        fs::create_dir(&old).unwrap();
        for name in SHIPPED {
            fs::copy(setup.install.0.join(name), old.join(name)).unwrap();
        }
        let program = setup.install.0.join(PROGRAM);
        fs::copy(r"C:\Windows\System32\ping.exe", &program).unwrap();
        fs::write(setup.staging.join(VERIFYING), b"").unwrap();
        let mut running = {
            use std::os::windows::process::CommandExt;
            std::process::Command::new(&program)
                .args(["-n", "20", "127.0.0.1"])
                .creation_flags(0x0800_0000)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap()
        };
        // As a virus scanner reads the new file, for a moment.
        let scanner = held_sharing(&program, READ);
        let scan = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(500));
            drop(scanner);
        });
        let found = settle(&setup.install.0, &setup.staging);
        scan.join().unwrap();
        let _ = running.kill();
        let _ = running.wait();
        assert_eq!(found, Found::PutBack(None));
        assert!(!setup.staging.exists());
        assert!(setup.install.0.join(REPLACED_PROGRAM).exists());
        assert_eq!(settle(&setup.install.0, &setup.staging), Found::Nothing);
        assert!(!setup.install.0.join(REPLACED_PROGRAM).exists());
        assert_eq!(setup.files(), set("old"));

        // A directory in PROGRAM's place must never be renamed aside during rollback.
        let setup = Setup::new();
        let old = setup.staging.join(OLD);
        fs::create_dir(&old).unwrap();
        for name in SHIPPED {
            fs::copy(setup.install.0.join(name), old.join(name)).unwrap();
        }
        fs::remove_file(setup.install.0.join(PROGRAM)).unwrap();
        fs::create_dir_all(setup.install.0.join(PROGRAM).join("held")).unwrap();
        fs::write(setup.staging.join(VERIFYING), b"").unwrap();
        assert!(matches!(settle(&setup.install.0, &setup.staging), Found::Problem(_)));
        assert!(!setup.install.0.join(REPLACED_PROGRAM).exists());
    }
}
