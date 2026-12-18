//! Storage changes run on a worker. Never move a live cluster or publish a partial Steam copy.
use super::*;
use crate::paths;

const OWNER: &[u8] = b"ARK Server Hub shared Steam download v1\n";

fn empty_or_owned(path: &Path, prepare: bool) -> io::Result<()> {
    paths::reject_reparse_root(path)?;
    let marker = path.join(steam::CACHE_MARK);
    match fs::symlink_metadata(&marker) {
        Ok(m) if m.is_file() && !paths::is_reparse(&m) && m.len() == OWNER.len() as u64 && fs::read(&marker)? == OWNER => return Ok(()),
        Ok(_) => return Err(io::Error::other("Unrecognized cache ownership file")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    match fs::read_dir(path) {
        Ok(mut entries) => {
            if entries.next().transpose()?.is_some() {
                return Err(io::Error::other(format!(
                    "{} already contains files. Choose another parent to keep them safe.",
                    path.display()
                )));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if !prepare {
                return Ok(());
            }
            fs::create_dir_all(path)?;
            return empty_or_owned(path, true);
        }
        Err(e) => return Err(e),
    }
    if prepare {
        crate::config::atomic_write_new_with(&marker, |file| file.write_all(OWNER))?;
    }
    Ok(())
}

impl Engine {
    /// Legacy caches predate ownership tags. Only a dedicated Hub folder is eligible at a custom path.
    pub(super) fn check_selected_cache(&self, cache: &Path, prepare: bool) -> Result<(), String> {
        let custom = {
            let config = self.config();
            if config.update_cache() != cache {
                return Err("The shared download location changed. Try again.".into());
            }
            !config.update_cache_parent.trim().is_empty()
        };
        if custom {
            empty_or_owned(cache, prepare).map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

#[cfg(any(feature = "desktop", test))]
mod edit {
    use super::*;
    use crate::paths::Real;

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct Locations {
        pub servers: PathBuf,
        pub cache_parent: String,
        pub cluster_base: String,
    }

    impl Locations {
        pub fn current(config: &Config) -> Self {
            Self {
                servers: config.default_servers_folder(),
                cache_parent: config.update_cache_parent.clone(),
                cluster_base: config.default_cluster_dir.clone(),
            }
        }

        pub fn cache(&self) -> PathBuf {
            let parent = self.cache_parent.trim();
            if parent.is_empty() { &self.servers } else { Path::new(parent) }.join("UpdateCache")
        }

        pub fn clusters(&self) -> Option<PathBuf> {
            let base = self.cluster_base.trim();
            (!base.is_empty()).then(|| Path::new(base).join("clusters"))
        }

        fn apply(&self, config: &mut Config) -> usize {
            let mut pinned = 0;
            if config.default_cluster_dir != self.cluster_base {
                // Preserve the effective location even on a running server, including across restarts.
                for server in &mut config.servers {
                    if !server.cluster_id.trim().is_empty() && server.cluster_dir.trim().is_empty() {
                        let old = server.cluster_folder();
                        if !old.is_empty() && old != self.cluster_base {
                            server.cluster_dir = old;
                            pinned += 1;
                        }
                    }
                }
            }
            config.default_cluster_dir.clone_from(&self.cluster_base);
            config.update_cache_parent.clone_from(&self.cache_parent);
            config.inherit_storage();
            pinned
        }
    }

    fn writable(folder: &Path) -> io::Result<()> {
        fs::create_dir_all(folder)?;
        let probe = folder.join(format!(".hub-write-{}", crate::config::new_id()));
        drop(fs::File::create_new(&probe)?);
        fs::remove_file(probe)
    }

    fn seed_cache(old: &Path, target: &Path, cancel: &AtomicBool, progress: impl FnMut(Stage)) -> io::Result<()> {
        let parent = target.parent().ok_or_else(|| io::Error::other("Choose a cache parent"))?;
        let staging = parent.join(format!(".hub-cache-{}", crate::config::new_id()));
        fs::create_dir(&staging)?;
        let result = (|| {
            empty_or_owned(&staging, true)?;
            let skip = [old.join(steam::CACHE_MARK), old.join("ShooterGame").join("Saved")];
            let failures = steam::copy_install(old, &staging, &skip, cancel, progress)?;
            if let Some(failure) = failures.first() {
                return Err(io::Error::other(failure.clone()));
            }
            steam::verify_copied_download(old, &staging)?;
            if !steam::download_complete(&staging) || cancel.load(Ordering::Relaxed) {
                return Err(io::Error::other("Cache copy incomplete or cancelled"));
            }
            paths::rename_new(&staging, target)
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(&staging);
        }
        result
    }

    struct Busy<'a>(&'a AtomicBool);
    impl Drop for Busy<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }

    impl Engine {
        fn check_clusters(&self, clusters: &Path, cache: &Path) -> Result<(), String> {
            let real = Real::of(clusters).map_err(|e| e.to_string())?;
            let overlaps = |path: &Path| -> Result<bool, String> {
                Ok(!path.as_os_str().is_empty() && Real::of(path).map_err(|e| e.to_string())?.overlaps(&real))
            };
            let steamcmd = PathBuf::from(self.config().steamcmd_path.clone());
            if overlaps(cache)? || overlaps(&steamcmd)? {
                return Err("Keep cluster storage separate from SteamCMD and the shared download".into());
            }
            for (_, planned, active) in self.file_profiles() {
                for server in [Some(planned), active?].into_iter().flatten() {
                    if overlaps(Path::new(&server.folder))? || overlaps(&server.backups_dir())? {
                        return Err(format!("Choose a cluster folder outside {}'s install and backups", server.name));
                    }
                }
            }
            Ok(())
        }

        pub(crate) fn change_storage(
            &self,
            before: Locations,
            mut next: Locations,
            reuse: bool,
            cancel: &AtomicBool,
            progress: impl FnMut(Stage),
        ) -> Result<String, String> {
            next.cache_parent = next.cache_parent.trim().to_owned();
            next.cluster_base = next.cluster_base.trim().to_owned();
            if self.file_work_running() || self.cache_busy.swap(true, Ordering::AcqRel) {
                return Err("Wait for updates, backups and file transfers to finish, then try again.".into());
            }
            let _busy = Busy(&self.cache_busy);
            self.check_saving_enabled().map_err(|e| e.to_string())?;
            let (old, target) = (before.cache(), next.cache());
            let changed = old != target;
            let checked = |e: io::Error| e.to_string();
            if before != Locations::current(&self.config()) || before.servers != next.servers {
                return Err("Storage settings changed. Reset this form and try again.".into());
            }
            for path in [Some(target.clone()), next.clusters()].into_iter().flatten() {
                paths::check_transfer_name(&path).map_err(checked)?;
                paths::reject_reparse_root(&path).map_err(checked)?;
            }
            let mut roots = vec![target.as_path()];
            let clusters = next.clusters();
            if let Some(dir) = &clusters {
                self.check_clusters(dir, &target)?;
                if changed {
                    self.check_clusters(dir, &old)?;
                }
                roots.push(dir);
            }
            self.check_cache(&target)?;
            if changed && Real::of(&old).map_err(checked)?.overlaps(&Real::of(&target).map_err(checked)?) {
                return Err("Choose a separate cache folder outside the current cache.".into());
            }
            if changed && reuse {
                roots.push(&old);
            }
            let claim = FileClaim::take(&roots)?;
            let mut outcome = "Storage settings saved.".to_string();
            let mut seeded = false;
            if let Some(dir) = &clusters {
                writable(dir).map_err(|e| format!("Cannot write to {}. {e}", dir.display()))?;
            }
            if changed || before.cache_parent != next.cache_parent {
                let parent = target.parent().ok_or("Choose a cache parent")?;
                writable(parent).map_err(|e| format!("Cannot write to {}. {e}", parent.display()))?;
                let exists = target.try_exists().map_err(checked)?;
                if exists && steam::download_complete(&target) && (next.cache_parent.is_empty() || target == old) {
                    // Pinning the current legacy download must not force a second download.
                    if !next.cache_parent.is_empty() && !target.join(steam::CACHE_MARK).exists() {
                        crate::config::atomic_write_new_with(&target.join(steam::CACHE_MARK), |file| file.write_all(OWNER))
                            .map_err(checked)?;
                    }
                } else {
                    empty_or_owned(&target, false).map_err(checked)?;
                }
                if changed && reuse && !exists && steam::download_complete(&old) {
                    self.check_cache(&old)?;
                    self.check_selected_cache(&old, false)?;
                    paths::reject_reparse_root(&old).map_err(checked)?;
                    if !steam::branch_is_public(&steam::installed_branch(&old)) {
                        return Err("Only public Steam builds can seed a shared cache.".into());
                    }
                    seed_cache(&old, &target, cancel, progress).map_err(checked)?;
                    seeded = true;
                    outcome = "Copied the shared download. The original is still available.".into();
                } else if steam::download_complete(&target) {
                    outcome = "Using the existing shared download.".into();
                } else {
                    outcome = "Storage saved. Steam will fill the cache on the next update.".into();
                }
            }
            if cancel.load(Ordering::Relaxed) || !claim.still_covers(&target) || clusters.as_ref().is_some_and(|p| !claim.still_covers(p)) {
                return Err("Cancelled or a folder changed. Storage settings were kept.".into());
            }
            self.check_cache(&target)?;
            if let Some(dir) = &clusters {
                self.check_clusters(dir, &target)?;
            }
            let pinned = {
                let mut config = self.config();
                if Locations::current(&config) != before || self.live().iter().any(file_work_in_progress) {
                    return Err("Settings changed or another job began. Review the folders and try again.".into());
                }
                next.apply(&mut config)
            };
            *lock(&self.cache_status) = None;
            *lock(&self.cache_overlap) = None;
            if changed {
                self.cache_failures.store(0, Ordering::Relaxed);
                // A local copy can inherit the previous download's age, never a fresh timestamp.
                let build = steam::installed_build(&target);
                let recent = seeded.then(|| self.downloaded_at(&old, build.as_deref())).flatten();
                *lock(&self.cache_downloaded) = recent.zip(build).map(|(at, id)| (target.clone(), id, at));
                self.note_cache_checked(&target, seeded && self.cache_checked(Some(&old)));
            }
            self.try_save()
                .map_err(|e| format!("Applied for this session only. Could not save settings. {e}"))?;
            if pinned > 0 {
                outcome.push_str(&format!(" Kept existing cluster paths for {pinned} server(s)."));
            }
            Ok(outcome)
        }
    }
}

#[cfg(any(feature = "desktop", test))]
pub(crate) use edit::Locations;

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn fixture() -> (Fixture, Arc<Engine>, Locations) {
        let dir = std::env::temp_dir().join(format!("hub-storage-{}", crate::config::new_id()));
        fs::create_dir_all(&dir).unwrap();
        let config = Config {
            servers_folder: dir.join("servers").display().to_string(),
            steamcmd_path: dir.join("steam").join("steamcmd.exe").display().to_string(),
            ..Config::default()
        };
        let paths = Locations::current(&config);
        let engine = Engine::new(config, false);
        engine.use_test_settings_target(&dir.join("settings.json"));
        (Fixture(dir), engine, paths)
    }

    fn build(cache: &Path) {
        fs::create_dir_all(cache.join("steamapps")).unwrap();
        fs::write(
            cache.join("steamapps/appmanifest_2430930.acf"),
            "\"StateFlags\" \"4\"\n\"buildid\" \"5\"\n\"TargetBuildID\" \"5\"\n",
        )
        .unwrap();
        fs::write(cache.join("game.dat"), b"verified files").unwrap();
    }

    #[test]
    fn independent_cache_seeds_once_and_protects_unrelated_data() {
        let (dir, engine, initial) = fixture();
        build(&initial.cache());
        engine.remember_download(&initial.cache());
        let downloaded = engine.downloaded_at(&initial.cache(), Some("5")).unwrap();
        let mut next = initial.clone();
        next.cache_parent = dir.0.join("fast").display().to_string();
        let cancel = AtomicBool::new(false);
        engine.change_storage(initial.clone(), next.clone(), true, &cancel, |_| {}).unwrap();
        assert_eq!(engine.config().update_cache(), next.cache());
        assert!(steam::download_complete(&initial.cache()));
        assert!(steam::download_complete(&next.cache()));
        assert_eq!(engine.downloaded_at(&next.cache(), Some("5")), Some(downloaded));
        assert_eq!(fs::read(next.cache().join("game.dat")).unwrap(), b"verified files");
        let install = dir.0.join("copy");
        fs::create_dir(&install).unwrap();
        assert_eq!(steam::copy_update(&next.cache(), &install, true, &cancel, |_| {}).unwrap(), 0);
        assert!(!install.join(steam::CACHE_MARK).exists());
        engine
            .change_storage(next.clone(), initial.clone(), true, &cancel, |_| panic!("existing cache must win"))
            .unwrap();
        fs::remove_file(next.cache().join(steam::CACHE_MARK)).unwrap();
        assert!(engine.change_storage(initial.clone(), next.clone(), true, &cancel, |_| {}).is_err());
        assert_eq!(engine.config().update_cache(), initial.cache());
        let claim = FileClaim::take(&[&next.cache()]).unwrap();
        assert!(engine.remove_cache_if_safe(&next.cache(), &claim).is_err());
        assert!(next.cache().join("game.dat").is_file());
    }

    #[test]
    fn cancel_does_not_publish_partial_cache_or_change_settings() {
        let (dir, engine, initial) = fixture();
        build(&initial.cache());
        let mut next = initial.clone();
        next.cache_parent = dir.0.join("other").display().to_string();
        let cancel = AtomicBool::new(false);
        assert!(engine
            .change_storage(initial.clone(), next.clone(), true, &cancel, |_| cancel
                .store(true, Ordering::Relaxed))
            .is_err());
        assert_eq!(engine.config().update_cache(), initial.cache());
        assert!(!next.cache().exists());
        assert!(steam::download_complete(&initial.cache()));
        assert!(!engine.cache_busy.load(Ordering::Acquire));
    }

    #[test]
    fn cluster_default_preserves_existing_members_and_applies_to_new_profiles() {
        let (dir, engine, initial) = fixture();
        let profile = |name: &str| Server {
            folder: dir.0.join("old").join(name).display().to_string(),
            cluster_id: "linked".into(),
            ..Server::default()
        };
        let alpha = engine.add_server(profile("alpha"));
        let old = launch::cluster_place(&engine.server(alpha).unwrap());
        let mut next = initial.clone();
        next.cluster_base = dir.0.join("new shared").display().to_string();
        engine
            .change_storage(initial, next.clone(), true, &AtomicBool::new(false), |_| {})
            .unwrap();
        assert_eq!(launch::cluster_place(&engine.server(alpha).unwrap()), old);
        let beta = engine.add_server(Server {
            cluster_id: "other".into(),
            ..profile("beta")
        });
        let server = engine.server(beta).unwrap();
        assert_eq!(
            launch::cluster_place(&server),
            ("other".to_owned(), PathBuf::from(&next.cluster_base))
        );
        assert!(server.cluster_dir.is_empty());
        assert!(engine.check_cache(&next.clusters().unwrap().join("bad")).is_err());
        assert!(engine.install_deletion_blocker(&next.cluster_base).is_some());
        let mut unsafe_paths = next.clone();
        unsafe_paths.cache_parent = next.clusters().unwrap().display().to_string();
        assert!(engine
            .change_storage(next, unsafe_paths, true, &AtomicBool::new(false), |_| {})
            .is_err());
    }

    #[test]
    fn offline_reuse_is_bound_to_both_path_and_build() {
        let (_dir, engine, initial) = fixture();
        let cache = initial.cache();
        build(&cache);
        engine.remember_download(&cache);
        assert!(engine.downloaded_at(&cache, Some("5")).is_some());
        assert!(engine.downloaded_at(&cache, Some("6")).is_none());
        assert!(engine.downloaded_at(&cache.join("other"), Some("5")).is_none());
    }
}
