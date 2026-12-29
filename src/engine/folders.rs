//! Which folder each server is in, and changing it.
use super::*;

/// Path components drop the "." parts and doubled slashes that a plain text comparison would miss.
fn tidy_folder(path: &str) -> PathBuf {
    Path::new(path.trim()).components().collect()
}

fn refused_folder_error(folder: &str) -> Option<String> {
    let trimmed = folder.trim();
    if !crate::paths::host::refused(Path::new(trimmed)) {
        return None;
    }
    Some(
        if trimmed.contains('\0') {
            "Choose a folder path without null characters"
        } else if Path::new(trimmed).components().any(|part| part == std::path::Component::ParentDir) {
            "Choose a folder path without \"..\" in it"
        } else {
            "Choose an ordinary folder path without device prefixes"
        }
        .into(),
    )
}

/// Why this server can't be pointed at its folder: starting it would replace the name or passwords of another
/// server that is already installed there. One whose own passwords are waited for is let, as they come from there.
fn replaces_another(server: &Server) -> Option<String> {
    if server.folder.trim().is_empty() || !server.installed() || server.start_hold().is_some() {
        return None;
    }
    let text = match crate::ini::read_text(&server.ini_dir().join("GameUserSettings.ini")) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => {
            return Some(format!(
                "That folder holds an ARK server whose settings couldn't be read, so the folder wasn't changed: {error}"
            ))
        }
    };
    let differs = |section: &str, key: &str, own: &str| {
        crate::ini::get(&text, section, key).is_some_and(|there| !there.trim().is_empty() && there.trim() != own.trim())
    };
    let other = differs("SessionSettings", "SessionName", &server.session_name)
        || differs("ServerSettings", "ServerAdminPassword", &server.rcon_password)
        || differs("ServerSettings", "ServerPassword", &server.server_password);
    other.then(|| "That folder already holds an ARK server with another name or other passwords, which this one would replace. Add it as a server already on this PC, or give this server the same name and passwords first.".into())
}

/// Resolve stable endpoints only. Numeric legacy web aliases are not profile endpoints.
fn server_index(config: &Config, endpoint: &str) -> Option<usize> {
    (!endpoint.is_empty())
        .then(|| config.servers.iter().position(|s| s.endpoint == endpoint))
        .flatten()
}

fn same_identity_fields(a: &Server, b: &Server) -> bool {
    a.folder == b.folder
        && a.session_name == b.session_name
        && a.rcon_password == b.rcon_password
        && a.server_password == b.server_password
        && a.start_hold() == b.start_hold()
}

fn owner_in(others: &[(String, String, String)], wanted: &Path, check_same: &mut impl FnMut(&Path, &Path) -> bool) -> Option<String> {
    if wanted.as_os_str().is_empty() || crate::paths::host::refused(wanted) {
        return None;
    }
    others
        .iter()
        .find(|(_, _, other)| {
            let other = tidy_folder(other);
            // A stored profile with a refused path (`..`/NUL on Linux) must not poison unrelated valid folders.
            !crate::paths::host::refused(&other) && check_same(&other, wanted)
        })
        .map(|(_, name, _)| name.clone())
}

impl Engine {
    /// Paths are built from the install folder, so without one they'd land in the app's own folder.
    pub fn has_folder(&self, server: &Server) -> bool {
        let set = !server.folder.trim().is_empty();
        if !set {
            self.toast(format!("Choose an install folder for {} first", server.name));
        }
        set
    }

    /// The name of another server that already has `folder` as its install folder. Two servers in one folder
    /// would share a world, and deleting one would destroy the other's. A different way of writing the same
    /// folder, such as a trailing `\.` or the other slash, counts as the same. `except` is the server being changed.
    pub fn folder_owner(&self, folder: &str, except: Option<usize>) -> Option<String> {
        let except_endpoint = except.and_then(|i| self.config().servers.get(i).map(|s| s.endpoint.clone()).filter(|id| !id.is_empty()));
        if except.is_some() && except_endpoint.is_none() {
            return self.folder_owner_filtered(folder, |i, _| Some(i) != except);
        }
        self.folder_owner_for(folder, except_endpoint.as_deref())
    }

    /// As `folder_owner`, excluding the server with `except_endpoint` rather than a list position.
    fn folder_owner_for(&self, folder: &str, except_endpoint: Option<&str>) -> Option<String> {
        self.folder_owner_filtered(folder, |_, s| except_endpoint.is_none_or(|ep| s.endpoint != ep))
    }

    fn folder_owner_filtered(&self, folder: &str, include: impl Fn(usize, &Server) -> bool) -> Option<String> {
        if folder.trim().is_empty() {
            return None;
        }
        let wanted = tidy_folder(folder);
        if crate::paths::host::refused(&wanted) {
            return None;
        }
        // Copied out first, as comparing can look at the disk and the settings must not be held meanwhile.
        let others: Vec<(String, String, String)> = {
            let config = self.config();
            config
                .servers
                .iter()
                .enumerate()
                .filter(|(i, s)| include(*i, s) && !s.folder.trim().is_empty())
                .map(|(_, s)| (s.endpoint.clone(), s.name.clone(), s.folder.clone()))
                .collect()
        };
        owner_in(&others, &wanted, &mut same_folder)
    }

    /// Gives a stopped server a new install folder, unless another server already uses it. Browse and a
    /// typed or pasted path both come through here, found by endpoint as the list can change meanwhile.
    pub(crate) fn set_folder(&self, endpoint: &str, folder: String, ticket: Option<u64>) -> Result<(), String> {
        self.set_folder_with(endpoint, folder, ticket, same_folder, replaces_another)
            .map(|_| ())
    }

    /// Returns `Ok(true)` when `folder` was written to the profile, or `Ok(false)` when superseded by a newer ticket.
    fn set_folder_with(
        &self,
        endpoint: &str,
        folder: String,
        ticket: Option<u64>,
        mut check_same: impl FnMut(&Path, &Path) -> bool,
        mut check_replaces: impl FnMut(&Server) -> Option<String>,
    ) -> Result<bool, String> {
        const MAX_ATTEMPTS: usize = 4;
        if server_index(&self.config(), endpoint).is_none() {
            return Err("That server was removed".into());
        }
        if let Some(why) = refused_folder_error(&folder) {
            return Err(why);
        }
        let wanted_trimmed = folder.trim();
        let wanted_tidy = (!wanted_trimmed.is_empty()).then(|| tidy_folder(wanted_trimmed));
        for _ in 0..MAX_ATTEMPTS {
            // Snapshot under the config lock, then release before any disk checks.
            let (server, others): (Server, Vec<(String, String, String)>) = {
                let config = self.config();
                let index = server_index(&config, endpoint).ok_or("That server was removed")?;
                let server = config.servers[index].clone();
                let others = config
                    .servers
                    .iter()
                    .filter(|s| s.endpoint != endpoint && !s.folder.trim().is_empty())
                    .map(|s| (s.endpoint.clone(), s.name.clone(), s.folder.clone()))
                    .collect();
                (server, others)
            };
            // Compared first, with nothing held, as it can read the disk. The rest is checked as it's stored.
            if let Some(owner) = wanted_tidy.as_deref().and_then(|wanted| owner_in(&others, wanted, &mut check_same)) {
                return Err(format!("{owner} already uses that folder. Pick a different one."));
            }
            // The same folder written another way is still this server's own.
            let same_as_current = !server.folder.trim().is_empty()
                && !wanted_trimmed.is_empty()
                && check_same(Path::new(server.folder.trim()), Path::new(wanted_trimmed));
            if !same_as_current {
                let candidate = Server {
                    folder: folder.clone(),
                    ..server.clone()
                };
                if let Some(why) = check_replaces(&candidate) {
                    return Err(why);
                }
            }
            let mut config = self.config();
            let live = self.live();
            let index = server_index(&config, endpoint).ok_or("That server was removed")?;
            if live.get(index).is_none_or(|l| l.state != State::Stopped) {
                return Err("The server is busy, so its folder wasn't changed".into());
            }
            // A newer change was asked for while this one was checked, so that one decides.
            if ticket.is_some_and(|ticket| !self.newest_folder_ticket(endpoint, ticket)) {
                return Ok(false);
            }
            let current = &config.servers[index];
            let others_unchanged = config
                .servers
                .iter()
                .filter(|s| s.endpoint != endpoint && !s.folder.trim().is_empty())
                .all(|s| others.iter().any(|(ep, _, f)| ep == &s.endpoint && f == &s.folder));
            if same_identity_fields(current, &server) && others_unchanged {
                config.servers[index].folder = folder;
                return Ok(true);
            }
        }
        Err("The server list changed, so the folder wasn't changed. Try again.".into())
    }

    /// A number for a new folder change to this server. Only the change with the newest is kept.
    pub(super) fn folder_ticket(&self, endpoint: &str) -> u64 {
        let mut tickets = lock(&self.folder_tickets);
        let ticket = tickets.entry(endpoint.to_string()).or_default();
        *ticket += 1;
        *ticket
    }

    fn newest_folder_ticket(&self, endpoint: &str, ticket: u64) -> bool {
        lock(&self.folder_tickets).get(endpoint) == Some(&ticket)
    }

    /// `set_folder` on a worker, as comparing folders can wait out a slow or disconnected drive and the
    /// window must keep drawing. A refusal is a toast; a change is saved.
    pub(crate) fn set_folder_later(self: &Arc<Self>, endpoint: String, folder: String) {
        let unchanged = {
            let config = self.config();
            server_index(&config, &endpoint).is_some_and(|i| config.servers[i].folder == folder)
        };
        if unchanged && !self.folder_changes_pending() && !lock(&self.folder_failures).contains_key(&endpoint) {
            return;
        }
        /// Counted from before the worker starts until it ends, even by a panic.
        struct Checking(Arc<Engine>);
        impl Drop for Checking {
            fn drop(&mut self) {
                self.0.folder_jobs.fetch_sub(1, Ordering::AcqRel);
            }
        }
        self.folder_jobs.fetch_add(1, Ordering::AcqRel);
        let checking = Checking(self.clone());
        let engine = self.clone();
        let ticket = self.folder_ticket(&endpoint);
        thread::spawn(move || {
            let _checking = checking;
            let result = engine.set_folder(&endpoint, folder.clone(), Some(ticket));
            engine.finish_folder_change(endpoint, folder, ticket, result);
        });
    }

    fn finish_folder_change(self: &Arc<Self>, endpoint: String, folder: String, ticket: u64, result: Result<(), String>) {
        match result {
            Ok(()) => {
                let newest = {
                    let tickets = lock(&self.folder_tickets);
                    if tickets.get(&endpoint) == Some(&ticket) {
                        lock(&self.folder_failures).remove(&endpoint);
                        true
                    } else {
                        false
                    }
                };
                // Save when this ticket is newest, or if its write landed before a newer ticket was issued.
                let committed = newest || {
                    let config = self.config();
                    server_index(&config, &endpoint).is_some_and(|i| config.servers[i].folder == folder)
                };
                if committed {
                    self.save_soon();
                }
            }
            // An older change being refused is no news once a newer one was asked for.
            Err(why) => {
                let newest = {
                    let tickets = lock(&self.folder_tickets);
                    if tickets.get(&endpoint) == Some(&ticket) {
                        lock(&self.folder_failures).insert(endpoint, why.clone());
                        true
                    } else {
                        false
                    }
                };
                if newest {
                    self.toast(why);
                }
            }
        }
    }

    /// The folder changes that were refused since this was last asked, which the person has already been told about.
    /// Closing asks to learn whether the folder typed last was taken, whichever way it was committed.
    pub(crate) fn take_folder_failures(&self) -> Vec<String> {
        lock(&self.folder_failures).drain().map(|(_, why)| why).collect()
    }

    #[cfg(test)]
    pub(crate) fn fail_folder_for_test(&self, endpoint: &str, why: &str) {
        lock(&self.folder_failures).insert(endpoint.to_string(), why.to_string());
    }

    /// Whether a folder change is still being checked, so the settings don't have it yet.
    pub(crate) fn folder_changes_pending(&self) -> bool {
        self.folder_jobs.load(Ordering::Acquire) > 0
    }

    /// Waits for the folder changes being checked to land, up to `limit`, as a slow drive can hold the check
    /// up. Returns whether they have.
    pub(crate) fn wait_for_folder_changes(&self, limit: Duration) -> bool {
        let end = Instant::now() + limit;
        while self.folder_changes_pending() {
            if Instant::now() >= end {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::TestDir;

    fn folder_path(root: &Path, parts: &[&str]) -> String {
        parts
            .iter()
            .fold(root.to_path_buf(), |path, part| path.join(part))
            .to_string_lossy()
            .into_owned()
    }

    fn server(name: &str, endpoint: &str, folder: String) -> Server {
        Server {
            name: name.into(),
            endpoint: endpoint.into(),
            folder,
            ..Server::default()
        }
    }

    fn wait_for_saver(engine: &Engine) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while engine.saver_busy.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::yield_now();
        }
        assert!(!engine.saver_busy.load(Ordering::SeqCst), "settings saver did not finish");
    }

    #[test]
    fn folder_owner_ignores_unrelated_stored_dot_dot_profile_while_set_folder_still_refuses_invalid_paths() {
        let root = TestDir::new("hub-folders-dotdot");
        let owner_dir = folder_path(&root, &["owner"]);
        let stored_bad = folder_path(&root, &["other", "..", "owner"]);
        let valid_new = folder_path(&root, &["fresh-valid"]);
        let engine = Engine::new(
            Config {
                servers: vec![
                    server("Owner", "owner", owner_dir.clone()),
                    server("Stored", "stored", stored_bad),
                    server("Fresh", "fresh", String::new()),
                ],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        // Stored's `..` path must never poison folder_owner for unrelated valid folders.
        assert_eq!(engine.folder_owner(&valid_new, Some(2)), None);
        assert_eq!(engine.folder_owner_for(&valid_new, Some("fresh")), None);
        assert_eq!(engine.folder_owner(&owner_dir, Some(2)).as_deref(), Some("Owner"));
        assert_eq!(engine.folder_owner_for(&owner_dir, Some("fresh")).as_deref(), Some("Owner"));
        // Stored's `..` path is refused on every platform and must not poison unrelated valid folders.
        assert_eq!(engine.folder_owner_for(&owner_dir, Some("owner")), None);
        // Setting a valid unrelated folder succeeds even with Stored present.
        assert_eq!(engine.set_folder("fresh", valid_new.clone(), None), Ok(()));
        assert_eq!(engine.server(2).unwrap().folder, valid_new);
        // A new path with `..` is refused on both Windows and Linux.
        let why = engine
            .set_folder("fresh", folder_path(&root, &["c", "..", "owner"]), None)
            .unwrap_err();
        assert!(why.contains("\"..\""), "{why}");
        assert_eq!(engine.server(2).unwrap().folder, valid_new);
        // A NUL byte in the new folder path is also refused without losing prior state.
        let nul = format!("{}\0bad", folder_path(&root, &["nul"]));
        assert!(engine.set_folder("fresh", nul, None).is_err());
        assert_eq!(engine.server(2).unwrap().folder, valid_new);
    }

    #[test]
    fn set_folder_rejects_numeric_index_alias_and_unknown_endpoint() {
        let root = TestDir::new("hub-folders-endpoint-only");
        let initial = folder_path(&root, &["initial"]);
        let engine = Engine::new(
            Config {
                servers: vec![server("First", "first-id", initial.clone())],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        // Numeric legacy alias "0" is not a server endpoint and must be rejected as removed.
        assert_eq!(
            engine.set_folder("0", folder_path(&root, &["other"]), None),
            Err("That server was removed".into())
        );
        assert_eq!(
            engine.set_folder("", folder_path(&root, &["other"]), None),
            Err("That server was removed".into())
        );
        assert_eq!(engine.server(0).unwrap().folder, initial);
    }

    #[test]
    fn headless_folder_change_survives_caller_disconnect_and_matches_desktop_fixture() {
        let root = TestDir::new("hub-folders-headless");
        std::fs::create_dir_all(&*root).unwrap();
        let owner_dir = folder_path(&root, &["owner"]);
        let stored_bad = folder_path(&root, &["legacy", "..", "somewhere"]);
        let wanted = folder_path(&root, &["fresh-new"]);

        // An existing ARK install on disk with a different session name / password.
        let occupied = Server {
            folder: folder_path(&root, &["occupied"]),
            ..Server::default()
        };
        std::fs::create_dir_all(occupied.win64()).unwrap();
        std::fs::create_dir_all(occupied.ini_dir()).unwrap();
        std::fs::write(occupied.server_exe(), "").unwrap();
        std::fs::write(
            occupied.ini_dir().join("GameUserSettings.ini"),
            "[SessionSettings]\nSessionName=SomeoneElse\n[ServerSettings]\nServerAdminPassword=other\n",
        )
        .unwrap();

        let base_config = Config {
            servers: vec![
                server("Owner", "owner", owner_dir.clone()),
                server("Stored", "stored", stored_bad),
                Server {
                    session_name: "FreshSession".into(),
                    rcon_password: "fresh-admin".into(),
                    ..server("Fresh", "fresh", String::new())
                },
            ],
            ..Config::default()
        };

        // legacy desktop fixture: applying the folder change to the stopped profile and persisting.
        let mut desktop_config = base_config.clone();
        desktop_config.servers[2].folder = wanted.clone();
        let desktop_engine = Engine::new(desktop_config, false);
        let desktop_target = root.join("desktop-config.json");
        desktop_engine.use_test_settings_target(&desktop_target);
        desktop_engine.save();
        let desktop_saved: Config = serde_json::from_slice(&std::fs::read(&desktop_target).unwrap()).unwrap();

        // Headless host: start the folder change, disconnect (drop) the caller handle while persistence is blocked.
        let host = Engine::new(base_config, false);
        let host_target = root.join("host-config.json");
        host.use_test_settings_target(&host_target);
        let blocked = lock(&host.save_lock);
        {
            let caller = Arc::clone(&host);
            caller.set_folder_later("fresh".into(), wanted.clone());
            // Wait for the folder check worker to commit and trigger save_soon before dropping caller.
            assert!(caller.wait_for_folder_changes(Duration::from_secs(5)));
        }
        assert!(!host_target.exists(), "save waits for save_lock");
        drop(blocked);
        wait_for_saver(&host);
        assert!(host.take_folder_failures().is_empty());

        let host_saved: Config = serde_json::from_slice(&std::fs::read(&host_target).unwrap()).unwrap();
        assert_eq!(host_saved.servers.len(), desktop_saved.servers.len());
        assert_eq!(host_saved.servers[2].endpoint, "fresh");
        assert_eq!(host_saved.servers[2].folder, desktop_saved.servers[2].folder);
        assert_eq!(host_saved.servers[2].rcon_password, desktop_saved.servers[2].rcon_password);
        // Strip sealed secret fields before JSON comparison, as each save uses a fresh encryption nonce.
        let normalized = |mut servers: Vec<Server>| {
            for s in &mut servers {
                s.rcon_password.clear();
                s.server_password.clear();
                s.webhook_url.clear();
            }
            serde_json::to_value(&servers).unwrap()
        };
        assert_eq!(normalized(host_saved.servers), normalized(desktop_saved.servers));

        // Conflicting folder (owned by Owner): refused, reported, prior folder preserved.
        {
            let caller = Arc::clone(&host);
            caller.set_folder_later("fresh".into(), owner_dir);
        }
        assert!(host.wait_for_folder_changes(Duration::from_secs(5)));
        let failures = host.take_folder_failures();
        assert!(failures.len() == 1 && failures[0].contains("Owner already uses"), "{failures:?}");
        assert_eq!(host.server(2).unwrap().folder, wanted);

        // Occupied ARK install with different session/passwords: refused, reported, prior folder preserved.
        {
            let caller = Arc::clone(&host);
            caller.set_folder_later("fresh".into(), occupied.folder.clone());
        }
        assert!(host.wait_for_folder_changes(Duration::from_secs(5)));
        let failures = host.take_folder_failures();
        assert!(
            failures.len() == 1 && failures[0].contains("already holds an ARK server"),
            "{failures:?}"
        );
        assert_eq!(host.server(2).unwrap().folder, wanted);

        // Busy server: refused, reported, prior folder preserved.
        host.live()[2].state = State::Running;
        {
            let caller = Arc::clone(&host);
            caller.set_folder_later("fresh".into(), folder_path(&root, &["while-running"]));
        }
        assert!(host.wait_for_folder_changes(Duration::from_secs(5)));
        let failures = host.take_folder_failures();
        assert!(failures.len() == 1 && failures[0].contains("busy"), "{failures:?}");
        assert_eq!(host.server(2).unwrap().folder, wanted);
        host.live()[2].state = State::Stopped;

        // Invalid path (`..` on Linux): refused, reported, prior folder preserved.
        if !cfg!(windows) {
            let caller = Arc::clone(&host);
            caller.set_folder_later("fresh".into(), folder_path(&root, &["bad", "..", "dir"]));
            drop(caller);
            assert!(host.wait_for_folder_changes(Duration::from_secs(5)));
            let failures = host.take_folder_failures();
            assert!(failures.len() == 1 && failures[0].contains("\"..\""), "{failures:?}");
            assert_eq!(host.server(2).unwrap().folder, wanted);
        }

        // Persisted config.json still matches the last accepted desktop fixture state.
        wait_for_saver(&host);
        let after_refusals: Config = serde_json::from_slice(&std::fs::read(&host_target).unwrap()).unwrap();
        assert_eq!(after_refusals.servers[2].folder, wanted);
    }

    #[test]
    fn set_folder_follows_endpoint_across_list_shift_and_catches_concurrent_owner_claim() {
        let root = TestDir::new("hub-folders-shift");
        let first_dir = folder_path(&root, &["first"]);
        let moved_dir = folder_path(&root, &["moved"]);
        let shared_dir = folder_path(&root, &["shared"]);

        // Part 1: removing another server mid-check shifts Target from index 1 to index 0.
        // set_folder must re-locate Target by endpoint and commit cleanly without holding locks during disk checks.
        let engine = Engine::new(
            Config {
                servers: vec![
                    server("First", "first", first_dir.clone()),
                    server("Target", "target", String::new()),
                ],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        let shifted = std::sync::atomic::AtomicBool::new(false);
        let result = engine.set_folder_with(
            "target",
            moved_dir.clone(),
            None,
            |a, b| {
                // Verify neither config nor live is held during disk comparison by mutating from another thread.
                if !shifted.swap(true, Ordering::SeqCst) {
                    let other = Arc::clone(&engine);
                    thread::spawn(move || {
                        let mut config = other.config();
                        let mut live = other.live();
                        config.servers.remove(0);
                        live.remove(0);
                    })
                    .join()
                    .unwrap();
                }
                same_folder(a, b)
            },
            |candidate| {
                // Verify neither config nor live is held during replaces_another disk check either.
                let other = Arc::clone(&engine);
                thread::spawn(move || {
                    let _config = other.config();
                    let _live = other.live();
                })
                .join()
                .unwrap();
                replaces_another(candidate)
            },
        );
        assert_eq!(result, Ok(true));
        assert_eq!(engine.config().servers.len(), 1);
        assert_eq!(engine.config().servers[0].endpoint, "target");
        assert_eq!(engine.config().servers[0].folder, moved_dir);

        // Part 2: another server claims the same folder while Target is checking disk.
        // Target's commit must notice the concurrent folder change, retry off-lock, and refuse it.
        let race_engine = Engine::new(
            Config {
                servers: vec![server("First", "first", first_dir), server("Target", "target", String::new())],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        let claimed = std::sync::atomic::AtomicBool::new(false);
        let claimed_path = shared_dir.clone();
        let why = race_engine
            .set_folder_with(
                "target",
                shared_dir,
                None,
                |a, b| {
                    if !claimed.swap(true, Ordering::SeqCst) {
                        let other = Arc::clone(&race_engine);
                        let claim = claimed_path.clone();
                        thread::spawn(move || {
                            other.config().servers[0].folder = claim;
                        })
                        .join()
                        .unwrap();
                    }
                    same_folder(a, b)
                },
                replaces_another,
            )
            .unwrap_err();
        assert!(why.contains("First already uses"), "{why}");
        assert!(race_engine.server(1).unwrap().folder.is_empty());
    }

    fn spawn_folder_change_with(
        engine: &Arc<Engine>,
        endpoint: String,
        folder: String,
        check_same: impl FnMut(&Path, &Path) -> bool + Send + 'static,
        check_replaces: impl FnMut(&Server) -> Option<String> + Send + 'static,
    ) {
        struct Checking(Arc<Engine>);
        impl Drop for Checking {
            fn drop(&mut self) {
                self.0.folder_jobs.fetch_sub(1, Ordering::AcqRel);
            }
        }
        engine.folder_jobs.fetch_add(1, Ordering::AcqRel);
        let checking = Checking(engine.clone());
        let worker = engine.clone();
        let ticket = engine.folder_ticket(&endpoint);
        thread::spawn(move || {
            let _checking = checking;
            let result = worker
                .set_folder_with(&endpoint, folder.clone(), Some(ticket), check_same, check_replaces)
                .map(|_| ());
            worker.finish_folder_change(endpoint, folder, ticket, result);
        });
    }

    #[test]
    fn rapid_folder_changes_keep_newest_ticket_and_never_hold_locks_during_disk_checks() {
        use std::sync::mpsc;

        let root = TestDir::new("hub-folders-rapid");
        std::fs::create_dir_all(&*root).unwrap();
        let owner_dir = folder_path(&root, &["owner"]);
        let slow_dir = folder_path(&root, &["slow"]);
        let newest_dir = folder_path(&root, &["newest"]);

        let engine = Engine::new(
            Config {
                servers: vec![server("Owner", "owner", owner_dir.clone()), server("Fresh", "fresh", String::new())],
                ..Config::default()
            },
            false,
        );
        let target = root.join("config.json");
        engine.use_test_settings_target(&target);

        // Case 1: older valid ticket blocks in disk check while newer refused ticket finishes first.
        // The older ticket must not overwrite the folder, clear the newer refusal, or trigger a stale save.
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let engine_for_lock_check = Arc::clone(&engine);
        spawn_folder_change_with(
            &engine,
            "fresh".into(),
            slow_dir.clone(),
            move |a, b| {
                // Prove config and live are unlocked while the slow disk check is blocked.
                let _c = engine_for_lock_check.config();
                let _l = engine_for_lock_check.live();
                drop(_l);
                drop(_c);
                let _ = entered_tx.send(());
                let _ = lock(&release_rx).recv();
                same_folder(a, b)
            },
            replaces_another,
        );
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // While older ticket is paused in disk check, newer ticket asks for Owner's folder (refused).
        engine.set_folder_later("fresh".into(), owner_dir.clone());
        let deadline = Instant::now() + Duration::from_secs(60);
        while lock(&engine.folder_failures).is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!lock(&engine.folder_failures).is_empty(), "newer refusal recorded");

        // Release older valid ticket: it must not win, must not save, and must not clear the newer refusal.
        release_tx.send(()).unwrap();
        assert!(engine.wait_for_folder_changes(Duration::from_secs(5)));
        wait_for_saver(&engine);
        assert!(engine.server(1).unwrap().folder.is_empty());
        assert!(!target.exists(), "superseded older ticket must not trigger a save");
        let failures = engine.take_folder_failures();
        assert!(
            failures.len() == 1 && failures[0].contains("Owner already uses"),
            "newer refusal preserved: {failures:?}"
        );

        // Case 2: older refused ticket blocks in disk check while newer valid ticket finishes first.
        // The older refusal must not add a stale failure or toast after the newer valid change lands.
        lock(&engine.toasts).clear();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        spawn_folder_change_with(
            &engine,
            "fresh".into(),
            owner_dir,
            move |a, b| {
                let _ = entered_tx.send(());
                let _ = lock(&release_rx).recv();
                same_folder(a, b)
            },
            replaces_another,
        );
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        engine.set_folder_later("fresh".into(), newest_dir.clone());
        let deadline = Instant::now() + Duration::from_secs(60);
        while engine.server(1).unwrap().folder != newest_dir && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(engine.server(1).unwrap().folder, newest_dir);

        release_tx.send(()).unwrap();
        assert!(engine.wait_for_folder_changes(Duration::from_secs(5)));
        wait_for_saver(&engine);
        assert_eq!(engine.server(1).unwrap().folder, newest_dir);
        assert!(engine.take_folder_failures().is_empty());
        assert!(lock(&engine.toasts).is_empty(), "stale refusal must not toast");
        let saved: Config = serde_json::from_slice(&std::fs::read(&target).unwrap()).unwrap();
        assert_eq!(saved.servers[1].folder, newest_dir);
    }

    #[test]
    fn set_folder_later_skips_unchanged_and_persists_endpoint_changes() {
        let root = TestDir::new("hub-folders-draft-commit");
        std::fs::create_dir_all(&*root).unwrap();
        let initial = folder_path(&root, &["initial"]);
        let updated = folder_path(&root, &["updated"]);
        let engine = Engine::new(
            Config {
                servers: vec![server("Fresh", "fresh", initial.clone())],
                ..Config::default()
            },
            false,
        );
        let target = root.join("config.json");
        engine.use_test_settings_target(&target);

        engine.set_folder_later("fresh".into(), initial);
        assert!(!engine.folder_changes_pending());
        assert!(!target.exists());

        engine.set_folder_later("fresh".into(), updated.clone());
        assert!(engine.wait_for_folder_changes(Duration::from_secs(5)));
        wait_for_saver(&engine);
        assert_eq!(engine.server(0).unwrap().folder, updated);
        let saved: Config = serde_json::from_slice(&std::fs::read(&target).unwrap()).unwrap();
        assert_eq!(saved.servers[0].folder, updated);
    }
}
