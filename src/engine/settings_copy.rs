//! Copying game INI settings between servers on the host.
use super::*;

pub(crate) fn settings_copy_sources(dir: &Path) -> Result<Vec<(&'static str, Vec<u8>)>, String> {
    let mut files = Vec::new();
    let mut errors = Vec::new();
    let mut missing = 0;
    for name in crate::ini::LOCKED_FILES {
        match crate::ini::read_local(&dir.join(name)) {
            Ok(bytes) => files.push((name, bytes)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => missing += 1,
            Err(error) => errors.push(format!("{name}: {error}")),
        }
    }
    if !errors.is_empty() {
        return Err(format!(
            "Settings copy failed: 0 copied, {missing} missing, {} unreadable. {}",
            errors.len(),
            errors.join("; ")
        ));
    }
    if files.is_empty() {
        return Err("Settings copy failed: the source has neither Game.ini nor GameUserSettings.ini (0 copied, 2 missing)".into());
    }
    Ok(files)
}

impl Engine {
    fn copy_settings_held(&self, source: &Server, target: &Server, port: u16) -> Result<String, String> {
        let to = endpoint_index(&self.config(), &target.endpoint).ok_or(LIST_MOVED)?;
        // The same files already: a copy would only write the target's passwords into the source's own file.
        if same_folder(&source.ini_dir(), &target.ini_dir()) {
            return Err(format!(
                "{} and {} run from one install, so they already share these settings files",
                source.name, target.name
            ));
        }
        // Other servers running from the target's install read these files too.
        // Given back when dropped, even if the copy panics.
        let sharing = self.hold_ini_sharing(to)?;
        if source.folder.trim().is_empty() {
            return Err("Settings copy failed: choose the source's install folder first (0 copied)".into());
        }
        crate::launch::not_held(target).map_err(|hold| format!("Settings copy failed: {hold} (0 copied)"))?;
        let inputs = settings_copy_sources(&source.ini_dir())?;
        let files: Vec<_> = inputs.iter().map(|(name, _)| *name).collect();
        let missing = crate::ini::LOCKED_FILES.len() - files.len();
        let indexes: Vec<_> = std::iter::once(to).chain(sharing.iter().copied()).collect();
        let dir = target.ini_dir();
        crate::ini::rollback_on_error(&dir, &files, || {
            self.keep_ini_queues(&indexes, &files, None)?;
            fs::create_dir_all(&dir)?;
            for (name, bytes) in inputs {
                let path = dir.join(name);
                // The source's identity, ports, credentials and admin list never reach the target.
                let bytes = if name == "GameUserSettings.ini" {
                    let text = crate::ini::decode_checked(&bytes)?;
                    let before = crate::ini::read_text(&path)?;
                    let copied = crate::launch::copied_game_user_settings(text.clone(), &before, target, to, port);
                    if text.trim().is_empty() && copied == text {
                        bytes
                    } else {
                        copied.into_bytes()
                    }
                } else {
                    bytes
                };
                crate::ini::write_unlocked(&path, &bytes)?;
            }
            self.commit_ini_queues(&indexes, &files, Default::default())
        })
        .map_err(|error| {
            format!(
                "Settings copy failed: 0 committed, {missing} missing, {} not committed. {error}",
                files.len()
            )
        })?;
        Ok(format!("Settings copied: {} copied, {missing} missing, 0 failed", files.len()))
    }

    /// Synchronously copies `Game.ini` and `GameUserSettings.ini` from `from_endpoint` to
    /// `to_endpoint`, returning the result directly for host API callers.
    pub(crate) fn copy_settings_between_sync(&self, from_endpoint: &str, to_endpoint: &str) -> Result<String, String> {
        let (source, to_index, target, port) = {
            let config = self.config();
            let from_index = endpoint_index(&config, from_endpoint).ok_or(LIST_MOVED)?;
            let to_index = endpoint_index(&config, to_endpoint).ok_or(LIST_MOVED)?;
            (
                config.servers[from_index].clone(),
                to_index,
                config.servers[to_index].clone(),
                config.dynamic_port,
            )
        };
        if target.folder.trim().is_empty() {
            return Err(format!("Choose an install folder for {} first", target.name));
        }
        let target_endpoint = target.endpoint.clone();
        if !self.hold_listed(&[(to_index, target_endpoint.clone())]) {
            return if endpoint_index(&self.config(), to_endpoint) != Some(to_index) {
                Err(LIST_MOVED.into())
            } else {
                Err("Stop the server and wait for its backup to finish first".into())
            };
        }
        struct Release<'a>(&'a Engine, String);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                if let Some(index) = endpoint_index(&self.0.config(), &self.1) {
                    self.0.release_all(&[index]);
                }
            }
        }
        let _release = Release(self, target_endpoint);
        self.copy_settings_held(&source, &target, port)
    }

    /// Copies `Game.ini` and `GameUserSettings.ini` from `from_endpoint` to `to_endpoint` on a
    /// background worker while holding the target (and any profiles sharing its INI folder) busy.
    /// Preserves the target's identity, ports, credentials and admin list, keeps and commits
    /// queued INI edits across all profiles sharing the target install, and rolls back on failure.
    pub(crate) fn copy_settings_between(self: &Arc<Self>, from_endpoint: &str, to_endpoint: &str) -> Result<(), String> {
        let (source, to_index, target, port) = {
            let config = self.config();
            let from_index = endpoint_index(&config, from_endpoint).ok_or(LIST_MOVED)?;
            let to_index = endpoint_index(&config, to_endpoint).ok_or(LIST_MOVED)?;
            (
                config.servers[from_index].clone(),
                to_index,
                config.servers[to_index].clone(),
                config.dynamic_port,
            )
        };
        if !self.has_folder(&target) {
            return Err(format!("Choose an install folder for {} first", target.name));
        }
        let target_endpoint = target.endpoint.clone();
        // Held as busy while the files are copied, so it can't start halfway through, and off the
        // caller's thread as the folders can be on a slow drive.
        let started = self.run_busy_as(to_index, Some(&target_endpoint), "Copying settings", move |engine| {
            engine.copy_settings_held(&source, &target, port)
        });
        if started {
            Ok(())
        } else if endpoint_index(&self.config(), to_endpoint) != Some(to_index) {
            Err(LIST_MOVED.into())
        } else {
            Err("Stop the server and wait for its backup to finish first".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::tests::within;
    use crate::paths::TestDir;

    fn wait_stopped(engine: &Engine) {
        assert!(
            within(Duration::from_secs(20), || {
                engine.live().iter().all(|entry| entry.state == State::Stopped)
            }),
            "settings copy never finished"
        );
    }

    #[test]
    fn headless_settings_copy_preserves_target_identity_ports_credentials_and_persists_after_disconnect() {
        let root = TestDir::new("hub-settings-copy-headless");
        let waiting = [[
            "GameUserSettings.ini".to_string(),
            "ServerSettings".to_string(),
            "XPMultiplier".to_string(),
            "9".to_string(),
        ]];
        let dummy = Server {
            name: "Dummy".into(),
            endpoint: "dummy".into(),
            folder: root.join("dummy").to_string_lossy().into_owned(),
            ..Server::default()
        };
        let source = Server {
            name: "Source".into(),
            endpoint: "src".into(),
            session_name: "Source Session".into(),
            folder: root.join("source").to_string_lossy().into_owned(),
            port: 7777,
            rcon_port: 27020,
            rcon_password: "src-admin-secret".into(),
            server_password: "src-join-secret".into(),
            pending_ini: waiting.to_vec(),
            ..Server::default()
        };
        let shared = root.join("target").to_string_lossy().into_owned();
        let sibling = Server {
            name: "Sibling".into(),
            endpoint: "sib".into(),
            folder: shared.clone(),
            pending_ini: waiting.to_vec(),
            ..Server::default()
        };
        let target = Server {
            name: "Target".into(),
            endpoint: "tgt".into(),
            session_name: "Target Session".into(),
            folder: shared,
            port: 7781,
            rcon_port: 27024,
            rcon_password: "tgt-admin-secret".into(),
            server_password: "tgt-join-secret".into(),
            pending_ini: waiting.to_vec(),
            ..Server::default()
        };
        fs::create_dir_all(source.ini_dir()).unwrap();
        fs::create_dir_all(target.ini_dir()).unwrap();
        let source_game_ini = "[/Script/ShooterGame.ShooterGameMode]\nMatingIntervalMultiplier=0.5\n";
        let source_gus = "\
[ServerSettings]
ServerAdminPassword=src-admin-secret
ServerPassword=src-join-secret
RCONPort=27020
XPMultiplier=4.5
[SessionSettings]
SessionName=Source Session
";
        let target_gus = "\
[ServerSettings]
ServerAdminPassword=tgt-admin-secret
ServerPassword=tgt-join-secret
RCONPort=27024
AdminListURL=\"http://example.invalid/admins.txt\"
XPMultiplier=1.0
[SessionSettings]
SessionName=Target Session
";
        fs::write(source.ini_dir().join("Game.ini"), source_game_ini).unwrap();
        fs::write(source.ini_dir().join("GameUserSettings.ini"), source_gus).unwrap();
        fs::write(target.ini_dir().join("GameUserSettings.ini"), target_gus).unwrap();

        let saved_path = root.join("app").join("config.json");
        let engine = Engine::new(
            Config {
                servers: vec![dummy, source.clone(), sibling, target.clone()],
                ..Config::default()
            },
            false,
        );
        engine.use_test_settings_target(&saved_path);

        // Shift indexes before copying: "src" moves 1->0, "sib" 2->1, "tgt" 3->2.
        engine.remove_server(0).unwrap();
        let held = lock(&engine.save_lock);
        let caller = engine.clone();
        caller.copy_settings_between("src", "tgt").unwrap();
        assert_eq!(engine.state_of(2), Some(State::Busy), "target is held while copying");
        drop(caller);
        drop(held);
        wait_stopped(&engine);

        assert_eq!(fs::read_to_string(target.ini_dir().join("Game.ini")).unwrap(), source_game_ini);
        let copied = fs::read_to_string(target.ini_dir().join("GameUserSettings.ini")).unwrap();
        assert_eq!(crate::ini::get(&copied, "ServerSettings", "XPMultiplier").as_deref(), Some("4.5"));
        assert_eq!(
            crate::ini::get(&copied, "ServerSettings", "ServerAdminPassword").as_deref(),
            Some("tgt-admin-secret")
        );
        assert_eq!(
            crate::ini::get(&copied, "ServerSettings", "ServerPassword").as_deref(),
            Some("tgt-join-secret")
        );
        assert_eq!(
            crate::ini::get(&copied, "SessionSettings", "SessionName").as_deref(),
            Some("Target Session")
        );
        assert_eq!(crate::ini::get(&copied, "ServerSettings", "RCONPort").as_deref(), Some("27024"));
        assert!(
            copied.contains("http://example.invalid/admins.txt"),
            "target admin list URL preserved: {copied}"
        );

        let persisted: Config = serde_json::from_slice(&fs::read(&saved_path).unwrap()).unwrap();
        assert_eq!(persisted.servers[0].pending_ini, waiting, "source queue kept");
        assert!(persisted.servers[1].pending_ini.is_empty(), "sibling queue cleared");
        assert!(persisted.servers[2].pending_ini.is_empty(), "target queue cleared");
    }

    #[test]
    fn headless_settings_copy_rolls_back_on_failure_and_refuses_shared_install() {
        let root = TestDir::new("hub-settings-copy-errors");
        let empty = root.join("empty");
        fs::create_dir_all(&empty).unwrap();
        assert!(settings_copy_sources(&empty).unwrap_err().contains("0 copied, 2 missing"));
        fs::write(empty.join("Game.ini"), b"[S]\nA=1\n").unwrap();
        assert_eq!(settings_copy_sources(&empty).unwrap(), [("Game.ini", b"[S]\nA=1\n".to_vec())]);
        #[cfg(unix)]
        {
            let link = empty.join("GameUserSettings.ini");
            std::os::unix::fs::symlink(empty.join("Game.ini"), &link).unwrap();
            assert!(settings_copy_sources(&empty).unwrap_err().contains("1 unreadable"));
            fs::remove_file(link).unwrap();
        }
        fs::create_dir(empty.join("GameUserSettings.ini")).unwrap();
        assert!(settings_copy_sources(&empty).unwrap_err().contains("1 unreadable"));

        let waiting = [[
            "GameUserSettings.ini".to_string(),
            "ServerSettings".to_string(),
            "XPMultiplier".to_string(),
            "9".to_string(),
        ]];
        let source = Server {
            name: "Source".into(),
            endpoint: "src".into(),
            folder: root.join("source").to_string_lossy().into_owned(),
            ..Server::default()
        };
        let target = Server {
            name: "Target".into(),
            endpoint: "tgt".into(),
            folder: root.join("target").to_string_lossy().into_owned(),
            pending_ini: waiting.to_vec(),
            ..Server::default()
        };
        let shared = Server {
            name: "Shared".into(),
            endpoint: "shr".into(),
            folder: source.folder.clone(),
            ..Server::default()
        };
        fs::create_dir_all(source.ini_dir()).unwrap();
        fs::create_dir_all(target.ini_dir()).unwrap();
        fs::write(source.ini_dir().join("Game.ini"), "[S]\nCopied=1\n").unwrap();
        fs::write(source.ini_dir().join("GameUserSettings.ini"), "[ServerSettings]\nXPMultiplier=4\n").unwrap();
        let original_target_gus = "[ServerSettings]\nXPMultiplier=1\n";
        fs::write(target.ini_dir().join("GameUserSettings.ini"), original_target_gus).unwrap();

        let saved_path = root.join("app").join("config.json");
        let engine = Engine::new(
            Config {
                servers: vec![source.clone(), target.clone(), shared],
                ..Config::default()
            },
            false,
        );
        engine.use_test_settings_target(&saved_path);

        // Numeric index aliases and missing endpoints are refused.
        assert!(engine.copy_settings_between("0", "1").is_err());
        assert!(engine.copy_settings_between("missing", "tgt").is_err());

        // Rollback on save failure: neither Game.ini nor GameUserSettings.ini changes, and queue stays.
        engine.fail_saves.store(true, Ordering::SeqCst);
        engine.copy_settings_between("src", "tgt").unwrap();
        wait_stopped(&engine);
        assert!(!target.ini_dir().join("Game.ini").exists(), "new file rolled back");
        assert_eq!(
            fs::read_to_string(target.ini_dir().join("GameUserSettings.ini")).unwrap(),
            original_target_gus,
            "existing file rolled back"
        );
        assert_eq!(engine.config().servers[1].pending_ini, waiting);

        // Shared install copy is refused and leaves the shared file untouched.
        engine.fail_saves.store(false, Ordering::SeqCst);
        let before_shared = fs::read_to_string(source.ini_dir().join("GameUserSettings.ini")).unwrap();
        engine.copy_settings_between("src", "shr").unwrap();
        wait_stopped(&engine);
        assert_eq!(
            fs::read_to_string(source.ini_dir().join("GameUserSettings.ini")).unwrap(),
            before_shared
        );
        // The worker releases the busy state before posting its result.
        assert!(
            within(Duration::from_secs(20), || {
                lock(&engine.toasts)
                    .iter()
                    .any(|t| t.text.contains("already share these settings files"))
            }),
            "{:?}",
            lock(&engine.toasts)
        );
    }
}
