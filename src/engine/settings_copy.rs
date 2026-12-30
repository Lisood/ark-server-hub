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

/// A server a copy goes to, as it was on screen when the copy was confirmed.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CopyTarget {
    pub endpoint: String,
    pub name: String,
    pub folder: String,
}

impl From<&Server> for CopyTarget {
    fn from(server: &Server) -> Self {
        Self {
            endpoint: server.endpoint.clone(),
            name: server.name.clone(),
            folder: server.folder.clone(),
        }
    }
}

type SettingsFiles = Vec<(&'static str, Vec<u8>)>;

/// The settings files `dir` has.
fn settings_files(dir: &Path) -> io::Result<SettingsFiles> {
    crate::ini::LOCKED_FILES
        .into_iter()
        .filter_map(|name| match crate::ini::read_local(&dir.join(name)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            read => Some(read.map(|bytes| (name, bytes))),
        })
        .collect()
}

/// Said of a file `source` doesn't have, as the copy leaves that one alone.
fn left_as_it_was(source: &str, files: &SettingsFiles) -> Option<String> {
    let missing = crate::ini::LOCKED_FILES
        .into_iter()
        .find(|name| files.iter().all(|(has, _)| has != name))?;
    Some(format!("{source} has no {missing}, so that file stayed as it was"))
}

/// Counts a batch of settings copies until dropped, even by a panic.
struct CopyRunning(Arc<Engine>);

impl Drop for CopyRunning {
    fn drop(&mut self) {
        self.0.copy_jobs.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Engine {
    /// The source's files, read in the settings files' turn so an edit is never half in them.
    fn read_copy_source(&self, source: &Server) -> Result<SettingsFiles, String> {
        if source.folder.trim().is_empty() {
            return Err("Settings copy failed: choose the source's install folder first (0 copied)".into());
        }
        let _turn = self.files_turn();
        settings_copy_sources(&source.ini_dir())
    }

    /// Copies `inputs`, or the source's files as they are now, to a server held by the caller. The files it had are
    /// kept in its settings backups first, and nothing changes if that can't be done.
    fn copy_settings_held(&self, source: &Server, inputs: Option<&SettingsFiles>, confirmed: &CopyTarget) -> Result<String, String> {
        let (to, target, port) = {
            let config = self.config();
            let to = endpoint_index(&config, &confirmed.endpoint).ok_or(LIST_MOVED)?;
            (to, config.servers[to].clone(), config.dynamic_port)
        };
        if target.folder != confirmed.folder {
            return Err("Settings copy failed: its install folder changed after you confirmed, so nothing was copied to it".into());
        }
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
        crate::launch::not_held(&target).map_err(|hold| format!("Settings copy failed: {hold} (0 copied)"))?;
        let read;
        let inputs = match inputs {
            Some(inputs) => inputs,
            None => {
                read = self.read_copy_source(source)?;
                &read
            }
        };
        let files: Vec<_> = inputs.iter().map(|(name, _)| *name).collect();
        let indexes: Vec<_> = std::iter::once(to).chain(sharing.iter().copied()).collect();
        let dir = target.ini_dir();
        let not_kept = |e: io::Error| {
            format!("Settings copy failed: its old settings couldn't be kept in the settings backups, so nothing changed ({e})")
        };
        let old = settings_files(&dir).map_err(not_kept)?;
        let queued = self.ini_queues(&indexes, &files);
        let folder = target.backups_dir().join(backup::SETTINGS_FOLDER);
        let safety = if old.is_empty() {
            None
        } else {
            backup::create_upload_copy(&old, &dir, &folder).map_err(not_kept)?
        };
        let wrote = std::cell::Cell::new(false);
        // The backups can be on a slow share and the window waits for the turn, so the copy is made before it.
        let stored = self.keep_queues(&queued, safety.as_deref()).map_err(not_kept).and_then(|()| {
            let _turn = self.files_turn();
            if settings_files(&dir).ok().as_ref() != Some(&old) || self.ini_queues(&indexes, &files) != queued {
                return Err("Settings copy failed: its settings changed meanwhile, so nothing was copied to it. Try again".into());
            }
            crate::ini::rollback_on_error(&dir, &files, || {
                wrote.set(true);
                fs::create_dir_all(&dir)?;
                for (name, bytes) in inputs {
                    let path = dir.join(name);
                    // The source's identity, ports, credentials and admin list never reach the target.
                    let copied = if *name == "GameUserSettings.ini" {
                        let text = crate::ini::decode_checked(bytes)?;
                        let before = crate::ini::read_text(&path)?;
                        let copied = crate::launch::copied_game_user_settings(text.clone(), &before, &target, to, port);
                        (!text.trim().is_empty() || copied != text).then(|| copied.into_bytes())
                    } else {
                        None
                    };
                    crate::ini::write_unlocked(&path, copied.as_deref().unwrap_or(bytes))?;
                }
                self.commit_ini_queues(&indexes, &files, Default::default())
            })
            .map_err(|error| {
                let mut error = error.to_string();
                if safety.is_none() {
                    error = error.replace(crate::ini::CHECK_BACKUP, "");
                }
                format!("Settings copy failed: {error}")
            })
        });
        let untouched = stored.is_err() && (!wrote.get() || settings_files(&dir).is_ok_and(|now| now == old));
        if let (Some(zip), true) = (&safety, untouched) {
            let _ = backup::delete_backup_file(&folder, zip);
        } else if self.settings_keep(to, &target) != usize::MAX {
            // Never in a folder another server keeps its backups in too, as its copies can't be told apart.
            backup::prune_upload_copies(&folder, safety.as_deref());
        }
        stored?;
        let mut done = format!("Game settings copied to {}", confirmed.name);
        if let Some(left) = left_as_it_was(&source.name, inputs) {
            done = format!("{done}. {left}.");
        }
        Ok(done)
    }

    /// Copies one server's settings to another and answers when it is done, for a connected desktop's request.
    pub(crate) fn copy_settings_between_sync(&self, from_endpoint: &str, to_endpoint: &str) -> Result<String, String> {
        let (source, target) = {
            let config = self.config();
            let from = endpoint_index(&config, from_endpoint).ok_or(LIST_MOVED)?;
            let to = endpoint_index(&config, to_endpoint).ok_or(LIST_MOVED)?;
            (config.servers[from].clone(), CopyTarget::from(&config.servers[to]))
        };
        self.copy_settings_now(&source, None, &target)
    }

    /// Holds the target and copies to it.
    fn copy_settings_now(&self, source: &Server, inputs: Option<&SettingsFiles>, target: &CopyTarget) -> Result<String, String> {
        if target.folder.trim().is_empty() {
            return Err(format!("Choose an install folder for {} first", target.name));
        }
        let to_index = endpoint_index(&self.config(), &target.endpoint).ok_or(LIST_MOVED)?;
        if !self.hold_listed(&[(to_index, target.endpoint.clone())]) {
            return if endpoint_index(&self.config(), &target.endpoint) != Some(to_index) {
                Err(LIST_MOVED.into())
            } else {
                Err("Stop the server and wait for its backup to finish first".into())
            };
        }
        struct Release<'a>(&'a Engine, &'a str);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                if let Some(index) = endpoint_index(&self.0.config(), self.1) {
                    self.0.release_all(&[index]);
                }
            }
        }
        let _release = Release(self, &target.endpoint);
        self.copy_settings_held(source, inputs, target)
    }

    /// Copies `Game.ini` and `GameUserSettings.ini` from `from_endpoint` to `target` on a
    /// background worker while holding the target (and any profiles sharing its INI folder) busy.
    /// Preserves the target's identity, ports, credentials and admin list, keeps and commits
    /// queued INI edits across all profiles sharing the target install, and rolls back on failure.
    pub(crate) fn copy_settings_between(self: &Arc<Self>, from_endpoint: &str, target: CopyTarget) -> Result<(), String> {
        let (source, to_index, now) = {
            let config = self.config();
            let from = endpoint_index(&config, from_endpoint).ok_or(LIST_MOVED)?;
            let to = endpoint_index(&config, &target.endpoint).ok_or(LIST_MOVED)?;
            (config.servers[from].clone(), to, config.servers[to].clone())
        };
        if !self.has_folder(&now) {
            return Err(format!("Choose an install folder for {} first", target.name));
        }
        let endpoint = target.endpoint.clone();
        // Held as busy while the files are copied, so it can't start halfway through, and off the
        // caller's thread as the folders can be on a slow drive.
        let started = self.run_busy_as(to_index, Some(&endpoint), "Copying settings", move |engine| {
            engine.copy_settings_held(&source, None, &target)
        });
        if started {
            Ok(())
        } else if endpoint_index(&self.config(), &endpoint) != Some(to_index) {
            Err(LIST_MOVED.into())
        } else {
            Err("Stop the server and wait for its backup to finish first".into())
        }
    }

    /// Copies one server's settings, read once, to each of `targets`. One after another, as servers of one install
    /// hold each other's files, and one that fails leaves the rest to go on. Ends with one line that names who got them
    /// and who didn't, and keeps a notice of why for each that didn't.
    pub(crate) fn copy_settings_to(self: &Arc<Self>, from_endpoint: &str, targets: Vec<CopyTarget>) {
        if let Err(why) = self.refuse_on_client_copy() {
            self.toast_error(why);
            return;
        }
        let Some(source) = self.config().servers.iter().find(|s| s.endpoint == from_endpoint).cloned() else {
            self.toast_error(LIST_MOVED);
            return;
        };
        // Closing waits for all of it, as between two servers none is busy.
        self.copy_jobs.fetch_add(1, Ordering::AcqRel);
        let running = CopyRunning(self.clone());
        thread::spawn(move || {
            let engine = &running.0;
            let caught = |copy: &dyn Fn() -> Result<String, String>| {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(copy))
                    .unwrap_or_else(|_| Err("The task stopped unexpectedly".to_string()))
            };
            let inputs = engine.read_copy_source(&source);
            let (mut copied, mut left) = (Vec::new(), Vec::new());
            for target in targets {
                let result = caught(&|| engine.copy_settings_now(&source, Some(inputs.as_ref().map_err(String::clone)?), &target));
                let name = target.name;
                let Err(why) = result else {
                    copied.push(name);
                    continue;
                };
                let server = engine.config().servers.iter().find(|s| s.endpoint == target.endpoint).cloned();
                let why = why.strip_prefix("Settings copy failed: ").unwrap_or(&why);
                engine.notify(
                    server.as_ref(),
                    crate::notices::Tone::Bad,
                    &format!("Game settings weren't copied to {name}: {why}"),
                );
                left.push(name);
            }
            let mut said = Vec::new();
            let [copied, left] = [copied, left].map(|names| all_names(&names));
            let tone = if left.is_empty() {
                said.push(format!("Game settings copied to {copied}"));
                crate::notices::Tone::Good
            } else {
                said.push(if copied.is_empty() {
                    format!("Game settings weren't copied to {left}")
                } else {
                    format!("Game settings copied to {copied}, but not to {left}")
                });
                said.push("Notifications say why".into());
                crate::notices::Tone::Bad
            };
            if !copied.is_empty() {
                said.extend(inputs.ok().and_then(|files| left_as_it_was(&source.name, &files)));
            }
            let end = if said.len() > 1 { "." } else { "" };
            engine.toast_only_with(tone, said.join(". ") + end);
        });
    }
}

/// `A`, `A and B` or `A, B and C`.
pub(crate) fn all_names(names: &[String]) -> String {
    match names {
        [rest @ .., last] if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        _ => names.concat(),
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
        caller.copy_settings_between("src", (&target).into()).unwrap();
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
    fn a_copy_to_several_servers_goes_on_past_the_ones_that_cant_take_it() {
        let root = TestDir::new("hub-settings-copy-many");
        let server = |name: &str, folder: &str, port: u16| Server {
            name: name.into(),
            endpoint: name.to_lowercase(),
            session_name: format!("{name} Session"),
            folder: root.join(folder).to_string_lossy().into_owned(),
            port,
            rcon_port: port + 1000,
            rcon_password: format!("{name}-admin"),
            server_password: format!("{name}-join"),
            ..Server::default()
        };
        let servers = vec![
            server("Source", "source", 7777),
            server("Runs", "runs", 7779),
            server("Shares", "source", 7781),
            server("First", "first", 7783),
            server("Last", "last", 7785),
        ];
        let gus = |server: &Server| server.ini_dir().join("GameUserSettings.ini");
        for server in &servers {
            fs::create_dir_all(server.ini_dir()).unwrap();
            let text = format!(
                "[ServerSettings]\nServerAdminPassword={}\nServerPassword={}\nRCONPort={}\nXPMultiplier=1\n[SessionSettings]\nSessionName={}\n",
                server.rcon_password, server.server_password, server.rcon_port, server.session_name
            );
            fs::write(gus(server), text).unwrap();
        }
        let from = fs::read_to_string(gus(&servers[0]))
            .unwrap()
            .replace("XPMultiplier=1", "XPMultiplier=4");
        fs::write(gus(&servers[0]), &from).unwrap();
        let engine = Engine::new(
            Config {
                no_save: true,
                servers: servers.clone(),
                ..Config::default()
            },
            false,
        );
        engine.use_test_settings_target(&root.join("app").join("config.json"));
        engine.live()[1].state = State::Running;
        let gone = server("Gone", "gone", 7787);
        let targets = [&servers[1], &servers[2], &gone, &servers[3], &servers[4]].map(CopyTarget::from);
        engine.copy_settings_to("source", targets.to_vec());
        let said = "Game settings copied to First and Last, but not to Runs, Shares and Gone. Notifications say why. Source has no Game.ini, so that file stayed as it was.";
        assert!(
            within(Duration::from_secs(20), || lock(&engine.toasts)
                .iter()
                .any(|toast| toast.text == said)),
            "{:?}",
            lock(&engine.toasts)
        );

        for server in &servers {
            let text = fs::read_to_string(gus(server)).unwrap();
            let has = |section: &str, key: &str| crate::ini::get(&text, section, key).unwrap_or_default();
            let rate = if ["First", "Last"].contains(&server.name.as_str()) {
                "4"
            } else {
                "1"
            };
            if !server.folder.ends_with("source") {
                assert_eq!(has("ServerSettings", "XPMultiplier"), rate, "{}", server.name);
                assert_eq!(has("ServerSettings", "ServerAdminPassword"), server.rcon_password);
                assert_eq!(has("ServerSettings", "ServerPassword"), server.server_password);
                assert_eq!(has("ServerSettings", "RCONPort"), server.rcon_port.to_string());
                assert_eq!(has("SessionSettings", "SessionName"), server.session_name);
            }
        }
        assert_eq!(
            fs::read_to_string(gus(&servers[2])).unwrap(),
            fs::read_to_string(gus(&servers[0])).unwrap()
        );
        let notices: Vec<String> = lock(&engine.notices).list().iter().map(|notice| notice.text.clone()).collect();
        for (name, why) in [
            ("Runs", "Stop the server"),
            ("Shares", "already share these settings files"),
            ("Gone", LIST_MOVED),
        ] {
            let told = notices
                .iter()
                .filter(|text| text.starts_with(&format!("Game settings weren't copied to {name}: ")) && text.contains(why));
            assert_eq!(told.count(), 1, "{name}: {notices:?}");
        }
        assert!(engine.live()[1].state == State::Running, "the running one is left alone");
        assert!(
            engine.live().iter().skip(2).all(|entry| entry.state == State::Stopped),
            "nobody stays busy"
        );
    }

    /// Servers with the ids `names`, each with both settings files in a folder of its own.
    fn installed(root: &TestDir, names: &[&str]) -> (Arc<Engine>, Vec<Server>) {
        let servers: Vec<Server> = names
            .iter()
            .map(|name| Server {
                name: name.to_uppercase(),
                endpoint: (*name).into(),
                folder: root.join(name).to_string_lossy().into_owned(),
                ..Server::default()
            })
            .collect();
        for server in &servers {
            fs::create_dir_all(server.ini_dir()).unwrap();
            for file in crate::ini::LOCKED_FILES {
                fs::write(server.ini_dir().join(file), rates(&server.endpoint)).unwrap();
            }
        }
        let engine = Engine::new(
            Config {
                no_save: true,
                servers: servers.clone(),
                ..Config::default()
            },
            false,
        );
        engine.use_test_settings_target(&root.join("app").join("config.json"));
        (engine, servers)
    }

    fn rates(of: &str) -> String {
        format!("[ServerSettings]\nOf={of}\n")
    }

    /// Whose settings `file` of `server` holds.
    fn holds(server: &Server, file: &str) -> String {
        let text = fs::read_to_string(server.ini_dir().join(file)).unwrap();
        crate::ini::get(&text, "ServerSettings", "Of").unwrap()
    }

    fn kept_copies(server: &Server) -> Vec<PathBuf> {
        let found = fs::read_dir(server.backups_dir().join(backup::SETTINGS_FOLDER));
        found.into_iter().flatten().map(|entry| entry.unwrap().path()).collect()
    }

    fn said(engine: &Engine, text: &str) {
        let told = || lock(&engine.toasts).iter().any(|toast| toast.text == text);
        assert!(within(Duration::from_secs(20), told), "{text}: {:?}", lock(&engine.toasts));
    }

    #[test]
    fn every_way_to_copy_settings_keeps_the_old_ones_first_or_changes_nothing() {
        for way in ["one", "several", "host"] {
            let root = TestDir::new(&format!("hub-settings-copy-kept-{way}"));
            let (engine, servers) = installed(&root, &["from", "to", "blocked"]);
            fs::remove_file(servers[0].ini_dir().join("GameUserSettings.ini")).unwrap();
            fs::create_dir_all(servers[2].backups_dir()).unwrap();
            fs::write(servers[2].backups_dir().join(backup::SETTINGS_FOLDER), "in the way").unwrap();
            for server in &servers[1..] {
                match way {
                    "one" => engine.copy_settings_between("from", server.into()).unwrap(),
                    "several" => engine.copy_settings_to("from", vec![server.into()]),
                    _ => {
                        let result = engine.copy_settings_between_sync("from", &server.endpoint);
                        engine.toast(result.unwrap_or_else(|why| why));
                    }
                }
                let kept = server.endpoint == "to";
                let done = "Game settings copied to TO. FROM has no GameUserSettings.ini, so that file stayed as it was.";
                if kept {
                    said(&engine, done);
                } else if way == "several" {
                    said(&engine, "Game settings weren't copied to BLOCKED. Notifications say why.");
                    let notices = lock(&engine.notices);
                    assert!(notices.list().iter().any(|n| n.text.contains("couldn't be kept")), "says why");
                } else {
                    let refused = || {
                        lock(&engine.toasts)
                            .iter()
                            .any(|t| t.text.contains("couldn't be kept in the settings backups"))
                    };
                    assert!(within(Duration::from_secs(20), refused), "{:?}", lock(&engine.toasts));
                }
                wait_stopped(&engine);
                assert_eq!(holds(server, "GameUserSettings.ini"), server.endpoint, "{way}");
                assert_eq!(holds(server, "Game.ini"), if kept { "from" } else { "blocked" }, "{way}");
            }
            let copies = kept_copies(&servers[1]);
            assert_eq!(copies.len(), 1, "{way}: {copies:?}");
            let mut zip = zip::ZipArchive::new(fs::File::open(&copies[0]).unwrap()).unwrap();
            for file in crate::ini::LOCKED_FILES {
                let mut text = String::new();
                io::Read::read_to_string(&mut zip.by_name(file).unwrap(), &mut text).unwrap();
                assert!(text.contains("Of=to"), "{way}: {file} {text}");
            }
        }
    }

    #[test]
    fn a_batch_goes_by_what_was_confirmed_reads_the_source_once_and_closing_waits_for_all_of_it() {
        let root = TestDir::new("hub-settings-copy-confirmed");
        let (engine, servers) = installed(&root, &["from", "first", "moved", "gone", "last"]);
        let (source, turns) = (servers[0].ini_dir().join("Game.ini"), std::sync::atomic::AtomicU32::new(0));
        *lock(&engine.before_turn) = Some(Box::new(move || {
            // After the first turn, which reads the source.
            if turns.fetch_add(1, Ordering::SeqCst) > 0 {
                fs::write(&source, rates("later")).unwrap();
            }
        }));
        let held = lock(&engine.ini_turn);
        engine.copy_settings_to("from", servers[1..].iter().map(CopyTarget::from).collect());
        assert!(engine.file_work_running(), "closing waits before the first server is busy");
        // Between the confirmation and the copy, one gets another folder, one goes and the rest move up.
        let elsewhere = root.join("elsewhere").to_string_lossy().into_owned();
        engine.config().servers[2].folder.clone_from(&elsewhere);
        engine.remove_server(3).unwrap();
        drop(held);
        said(
            &engine,
            "Game settings copied to FIRST and LAST, but not to MOVED and GONE. Notifications say why.",
        );
        assert!(
            within(Duration::from_secs(20), || !engine.file_work_running()),
            "and no longer than that"
        );
        *lock(&engine.before_turn) = None;
        let now: Vec<_> = servers.iter().map(|server| holds(server, "Game.ini")).collect();
        assert_eq!(now, ["later", "from", "moved", "gone", "from"]);
        assert!(!Path::new(&elsewhere).exists(), "nor to the folder it has now");
        let notices: Vec<String> = lock(&engine.notices).list().iter().map(|n| n.text.clone()).collect();
        assert!(
            notices
                .iter()
                .any(|text| text.contains("MOVED: its install folder changed after you confirmed")),
            "{notices:?}"
        );
    }

    #[test]
    fn a_target_that_changes_while_its_old_settings_are_kept_is_left_alone() {
        let root = TestDir::new("hub-settings-copy-meanwhile");
        let (engine, servers) = installed(&root, &["from", "to"]);
        let (target, turns) = (servers[1].ini_dir().join("Game.ini"), std::sync::atomic::AtomicU32::new(0));
        *lock(&engine.before_turn) = Some(Box::new(move || {
            // The second turn is the one the files are replaced in.
            if turns.fetch_add(1, Ordering::SeqCst) == 1 {
                fs::write(&target, rates("somebody")).unwrap();
            }
        }));
        let why = engine.copy_settings_between_sync("from", "to").unwrap_err();
        assert!(why.contains("changed meanwhile"), "{why}");
        assert_eq!(holds(&servers[1], "Game.ini"), "somebody");
        assert_eq!(holds(&servers[1], "GameUserSettings.ini"), "to");
        assert!(kept_copies(&servers[1]).is_empty(), "nothing was replaced, so nothing is kept");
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
                servers: vec![source.clone(), target.clone(), shared.clone()],
                ..Config::default()
            },
            false,
        );
        engine.use_test_settings_target(&saved_path);

        // Numeric index aliases and missing endpoints are refused.
        let numbered = CopyTarget {
            endpoint: "1".into(),
            ..(&target).into()
        };
        assert!(engine.copy_settings_between("0", numbered).is_err());
        assert!(engine.copy_settings_between("missing", (&target).into()).is_err());

        // Rollback on save failure: neither Game.ini nor GameUserSettings.ini changes, and queue stays.
        engine.fail_saves.store(true, Ordering::SeqCst);
        engine.copy_settings_between("src", (&target).into()).unwrap();
        wait_stopped(&engine);
        assert!(!target.ini_dir().join("Game.ini").exists(), "new file rolled back");
        assert_eq!(
            fs::read_to_string(target.ini_dir().join("GameUserSettings.ini")).unwrap(),
            original_target_gus,
            "existing file rolled back"
        );
        assert_eq!(engine.config().servers[1].pending_ini, waiting);
        assert!(
            kept_copies(&target).is_empty(),
            "nothing was replaced, so no copy pushes an older one out"
        );

        // Shared install copy is refused and leaves the shared file untouched.
        engine.fail_saves.store(false, Ordering::SeqCst);
        let before_shared = fs::read_to_string(source.ini_dir().join("GameUserSettings.ini")).unwrap();
        engine.copy_settings_between("src", (&shared).into()).unwrap();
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
