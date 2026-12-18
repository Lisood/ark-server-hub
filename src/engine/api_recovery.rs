//! One-launch override. Only a fresh, attributable AsaApi 2.11 retry loop may request it unattended.
use super::*;
use std::io::Read;
use std::time::SystemTime;

const OBSERVE: Duration = Duration::from_secs(300);
const POLL: Duration = Duration::from_secs(5);
const MARKER: &[u8] = b"ArkAPI cache recovery attempted\n";
const WARNING: &str = "ArkAPI keeps failing to download a cache for this game build and has no verified local copy. Stop the server to start once without ArkAPI from Server plugins.";
const CHANGED: &str = "The profile or its start changed. Check Server plugins before trying again.";

fn layout(server: &Server) -> Result<(), String> {
    if !cfg!(windows) || server.folder.trim().is_empty() || !server.server_exe().is_file() {
        return Err("This action needs an installed Windows server.".into());
    }
    match fs::symlink_metadata(server.win64().join("Version.dll")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        _ => Err("Cannot bypass ArkAPI. Version.dll may load it even on a direct start. Check the Win64 folder.".into()),
    }
}

pub(super) fn permitted(current: &Server, original: &Server, automatic: bool) -> bool {
    current.endpoint == original.endpoint
        && current.folder == original.folder
        && current.use_server_api
        && (!automatic || (current.api_cache_fallback && launch::armed_one_shots(current).is_empty()))
}

fn marker(server: &Server) -> Option<PathBuf> {
    launch::launch_record(server).map(|path| path.with_extension("api-recovery"))
}

fn claim_recovery(server: &Server) -> bool {
    marker(server).is_some_and(|path| crate::config::atomic_write_new_with(&path, |f| f.write_all(MARKER)).is_ok())
}

fn clear_recovery(server: &Server) {
    let Some(path) = marker(server) else { return };
    if fs::symlink_metadata(&path).is_ok_and(|m| m.is_file() && m.len() == MARKER.len() as u64)
        && fs::read(&path).is_ok_and(|bytes| bytes == MARKER)
    {
        let _ = fs::remove_file(path);
    }
}

fn available(entry: &Live, server: &Server) -> bool {
    entry.start_retry.is_none()
        && entry.restart_wanted.is_none()
        && entry.bulk_restart.is_none()
        && !(entry.update_available && server.auto_update)
}

impl Engine {
    pub(crate) const API_BYPASS_SUPPORTED: bool = cfg!(windows);

    #[cfg(feature = "desktop")]
    pub(crate) fn request_api_bypass(self: &Arc<Self>, index: usize, server: Server, generation: u64) {
        let engine = self.clone();
        thread::spawn(move || {
            if let Err(error) = engine.run_without_api(index, &server, generation, None, false) {
                engine.fail(Some(index), &error);
            }
        });
    }

    fn competing_work(&self, index: usize) -> bool {
        lock(&self.queue).iter().any(|q| q.index() == index) || lock(&self.pending_restarts).contains(&index)
    }

    pub(super) fn run_without_api(
        &self,
        index: usize,
        server: &Server,
        generation: u64,
        cancel: Option<&Arc<AtomicBool>>,
        automatic: bool,
    ) -> Result<(), String> {
        self.refuse_on_client_copy()?;
        layout(server)?;
        let plan = PlannedStart::new(index, &server.endpoint, Some(generation));
        {
            let config = self.config();
            let current = config
                .servers
                .get(index)
                .filter(|s| permitted(s, server, automatic))
                .ok_or(CHANGED)?;
            let mut live = self.live();
            let entry = live.get_mut(index).ok_or(CHANGED)?;
            if entry.state != State::Stopped
                || entry.run_generation != generation
                || self.session_ending()
                || cancel.is_some_and(|c| !Arc::ptr_eq(c, &entry.cancel) || c.load(Ordering::Relaxed))
                || (automatic && (cancel.is_none() || entry.api_watch.loader.as_ref().is_none_or(Process::alive)))
                || (!automatic && entry.after_stop)
            {
                return Err(CHANGED.into());
            }
            if !available(entry, current) || self.competing_work(index) {
                return Err("Finish the waiting update or restart before starting without ArkAPI.".into());
            }
            plan.claim(entry);
        }
        // Keep the one-shot bypass bound to this run and token. A normal queued start would
        // silently switch back to the loader that just failed.
        let result = loop {
            if self.session_ending() || self.live().get(index).is_none_or(|entry| called_off(entry, Some(plan.token))) {
                break Err(CHANGED.into());
            }
            if self.start_paused_for(index) {
                thread::sleep(startup::TURN_CHECK);
                continue;
            }
            match self.start_selected(
                index,
                Some(&server.endpoint),
                Some(generation),
                Some(plan.token),
                Some((server, automatic)),
            ) {
                Err(why) if why == startup::START_PAUSED => thread::sleep(startup::TURN_CHECK),
                result => break result,
            }
        };
        // Removing an earlier profile while waiting can shift this one.
        if let Some(entry) = self.live().iter_mut().find(|entry| !called_off(entry, Some(plan.token))) {
            entry.start_retry = None;
        }
        result
    }

    pub(super) fn check_direct_start(&self, index: usize, server: &Server, automatic: bool) -> Result<(), String> {
        layout(server)?;
        if install_process(server).is_some() {
            return Err("The previous server or loader has not exited. Check it before starting without ArkAPI.".into());
        }
        let config = self.config();
        let current = config
            .servers
            .get(index)
            .filter(|s| permitted(s, server, automatic))
            .ok_or(CHANGED)?;
        let live = self.live();
        let entry = live.get(index).ok_or(CHANGED)?;
        if !entry.launching
            || entry.state != State::Starting
            || entry.cancel.load(Ordering::Relaxed)
            || self.session_ending()
            || (entry.update_available && current.auto_update)
            || self.competing_work(index)
        {
            return Err(CHANGED.into());
        }
        Ok(())
    }

    pub(crate) fn recovery_held(&self, server: &Server) -> bool {
        cfg!(windows)
            && server.use_server_api
            && server.api_cache_fallback
            && marker(server).is_some_and(|p| p.try_exists().unwrap_or(true))
    }

    pub(crate) fn watch_api_cache(self: &Arc<Self>, index: usize, server: &Server) {
        if !Self::API_BYPASS_SUPPORTED {
            return;
        }
        let now = Instant::now();
        let check = self.with_profile_live(index, server, |entry| {
            if entry.state == State::Running && entry.api_watch.owned {
                entry.api_watch = CacheWatch::default();
                entry.api_warning = None;
                return Some(None);
            }
            if entry.state != State::Starting || !server.use_server_api || !candidate(entry) {
                if entry.api_warning.as_deref() == Some(WARNING)
                    || !server.use_server_api
                    || !server.auto_start
                    || !server.api_cache_fallback
                {
                    entry.api_warning = None;
                }
                return None;
            }
            if entry.api_watch.next.is_some_and(|at| at > now) {
                return None;
            }
            let since = entry.api_watch.since?;
            entry.api_watch.next = Some(now + POLL);
            Some(Some((RunKey::capture(index, server, entry), since, entry.api_watch.clone())))
        });
        let Some(Some(check)) = check else { return };
        let Some((run, since, mut watch)) = check else {
            // A successful owned start resets the attempt even if the operator has since opted out.
            clear_recovery(server);
            return;
        };
        let Some((pid, Some(_))) = run.process else { return };
        // Read and parse outside both the configuration and live locks used by the UI.
        let retry = match snapshot(server, pid, since) {
            Some(log) => watch.observe(log, Instant::now()),
            None => {
                watch.observed_at = None;
                false
            }
        };
        let Some(Some(notify)) = self.with_profile_live(index, server, |entry| {
            if !run.matches(entry) || entry.state != State::Starting || !candidate(entry) {
                return None;
            }
            entry.api_watch = watch;
            if entry.api_watch.since.is_none() || entry.api_watch.observed_at.is_none() {
                entry.api_warning = None;
            }
            if !retry {
                return None;
            }
            entry.api_warning = Some(WARNING.into());
            let notify = !entry.api_watch.notified;
            if notify {
                entry.note(WARNING);
                entry.api_watch.notified = true;
            }
            Some(notify)
        }) else {
            return;
        };
        if !server.api_cache_fallback || !self.recovery_safe(server, &run) || !claim_recovery(server) {
            if notify {
                self.toast(format!("{}: {WARNING}", server.name));
            }
            return;
        }
        if !self.stop_checked_at(
            index,
            Some(&server.endpoint),
            (None, None),
            "to start once without ArkAPI.",
            After::CacheRestart,
            |entry, current| {
                current.is_some_and(|s| permitted(s, server, true) && available(entry, s))
                    && entry.state == State::Starting
                    && run.matches(entry)
                    && candidate(entry)
                    && !self.competing_work(index)
            },
        ) {
            clear_recovery(server);
            self.with_profile_live(index, server, |entry| {
                entry.note("ArkAPI recovery was cancelled. Check the server before starting again.")
            });
        }
    }

    pub(super) fn recovery_safe(&self, server: &Server, run: &RunKey) -> bool {
        let Some((pid, Some(_))) = run.process else { return false };
        if self.session_ending()
            || self.refuse_on_client_copy().is_err()
            || layout(server).is_err()
            || self.on_install(&server.folder).len() != 1
            || self.competing_work(run.index)
            || self.needs_repair(server)
        {
            return false;
        }
        let Some(current) = self
            .server(run.index)
            .filter(|s| permitted(s, server, true) && s.start_hold().is_none())
        else {
            return false;
        };
        let Some(Some((since, last, loader, observed))) = self.with_profile_live(run.index, server, |entry| {
            if !run.matches(entry) || !candidate(entry) || !available(entry, &current) {
                return None;
            }
            Some((
                entry.api_watch.since?,
                entry.api_watch.last.clone()?,
                entry.api_watch.loader.clone()?,
                entry.api_watch.observed_at?,
            ))
        }) else {
            return false;
        };
        // Normal reporting may follow a port match. Recovery requires the actual child of our open loader handle.
        loader.created().is_some()
            && loader.alive()
            && process::find_started_by(&server.server_exe(), loader.pid(), &[], |_| false) == Some(pid)
            && snapshot(server, pid, since).as_ref() == Some(&last)
            && observed.elapsed() <= POLL * 3
    }
}

pub(super) fn candidate(entry: &Live) -> bool {
    entry.api_mode == ApiMode::Loader
        && !entry.adopted
        && !entry.launching
        && !entry.on_loader
        && entry.game_seen
        && entry.log_pos == 0
        && entry.event_counts[crate::logwatch::Event::Ready.slot()] == 0
        && entry.last_answer.is_none()
        && !entry.cancel.load(Ordering::Relaxed)
}

#[derive(Clone, Default)]
pub(crate) struct CacheWatch {
    observed_at: Option<Instant>,
    notified: bool,
    since: Option<SystemTime>,
    next: Option<Instant>,
    first: Option<Instant>,
    last: Option<Arc<Snapshot>>,
    loader: Option<Process>,
    pub(super) owned: bool,
}

impl CacheWatch {
    pub(super) fn begin(&mut self, since: SystemTime, loader: Process) {
        self.since = Some(since);
        self.loader = Some(loader);
    }

    fn observe(&mut self, log: Arc<Snapshot>, now: Instant) -> bool {
        let recent = self
            .observed_at
            .replace(now)
            .is_some_and(|at| now.saturating_duration_since(at) <= POLL * 3);
        if let Some(previous) = &self.last {
            if previous.path != log.path || previous.created != log.created || !log.text.starts_with(&previous.text) {
                self.since = None;
                return false;
            }
            if previous.text == log.text {
                return false;
            }
        }
        let retries = failures(&log.text);
        self.last = Some(log);
        match retries {
            None => {
                self.since = None;
                false
            }
            Some(0) => false,
            Some(count) => {
                let elapsed = now.saturating_duration_since(*self.first.get_or_insert(now));
                recent && count >= 3 && elapsed >= OBSERVE
            }
        }
    }
}

#[derive(PartialEq)]
struct Snapshot {
    path: PathBuf,
    created: SystemTime,
    text: String,
}

fn bounded(path: &Path) -> Option<(SystemTime, String)> {
    const LIMIT: u64 = 256 * 1024;
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > LIMIT {
        return None;
    }
    let mut text = String::new();
    fs::File::open(path).ok()?.take(LIMIT + 1).read_to_string(&mut text).ok()?;
    if text.len() as u64 != meta.len() || !text.ends_with('\n') && path.extension()? == "log" {
        return None;
    }
    Some((meta.created().ok()?, text))
}

fn snapshot(server: &Server, pid: u32, since: SystemTime) -> Option<Arc<Snapshot>> {
    let config = server.win64().join("config.json");
    if config.try_exists().ok()? {
        let value: serde_json::Value = serde_json::from_str(&bounded(&config)?.1).ok()?;
        if value
            .get("settings")
            .and_then(|s| s.get("StaticLogPath"))
            .is_some_and(|p| p.as_str() != Some(""))
        {
            return None;
        }
    }
    let prefix = format!("ArkApi_{pid}_");
    let mut found = None;
    for (n, file) in fs::read_dir(server.win64().join("logs")).ok()?.enumerate() {
        if n >= 512 {
            return None;
        }
        let file = file.ok()?;
        let name = file.file_name();
        let name = name.to_str()?;
        let Some(stamp) = name.strip_prefix(&prefix).and_then(|s| s.strip_suffix(".log")) else {
            continue;
        };
        let path = file.path();
        let (created, text) = bounded(&path)?;
        if created < since {
            continue;
        }
        if found.is_some() || chrono::NaiveDateTime::parse_from_str(stamp, "%Y-%m-%d_%H-%M").is_err() {
            return None;
        }
        found = Some(Arc::new(Snapshot { path, created, text }));
    }
    found
}

// Count complete rounds only when the last record still says the API is sleeping between attempts.
fn failures(log: &str) -> Option<usize> {
    let mut version = false;
    let mut archive = None;
    #[derive(PartialEq)]
    enum Phase {
        Idle,
        Checking,
        Missing,
        Downloading,
    }
    let mut phase = Phase::Idle;
    let mut count = 0;
    let mut retry = false;
    for line in log.lines() {
        let (date, record) = line.split_once(" [API][")?;
        chrono::NaiveDateTime::parse_from_str(date, "%m/%d/%y %H:%M").ok()?;
        let (level, msg) = record.split_once("] ")?;
        retry = false;
        if msg.starts_with("ARK:SA Api V") {
            if version || level != "info" || msg != "ARK:SA Api V2.11" {
                return None;
            }
            version = true;
        } else if let Some(name) = msg.strip_prefix("Checking for a verified local cache for ") {
            let hash = name.strip_suffix(".zip")?;
            if !version
                || phase != Phase::Idle
                || level != "info"
                || hash.len() != 64
                || !hash.bytes().all(|b| b.is_ascii_hexdigit())
                || archive.is_some_and(|old| old != name)
            {
                return None;
            }
            archive = Some(name);
            phase = Phase::Checking;
        } else if msg == "No verified local cache matches the current executable" {
            if phase != Phase::Checking || level != "info" {
                return None;
            }
            phase = Phase::Missing;
        } else if let Some(name) = msg.strip_prefix("Downloading cache archive ") {
            if phase != Phase::Missing || level != "info" || Some(name) != archive {
                return None;
            }
            phase = Phase::Downloading;
        } else if let Some(message) = msg.strip_prefix("Cache archive ") {
            let (name, wait) = message.split_once(" is unavailable or invalid. Retrying in ")?;
            let seconds: u32 = wait.strip_suffix(" seconds.")?.parse().ok()?;
            if Some(name) != archive || phase != Phase::Downloading || !matches!(level, "warning" | "warn") || !(30..=60).contains(&seconds)
            {
                return None;
            }
            phase = Phase::Idle;
            count += 1;
            retry = true;
        } else if msg.contains("verified local cache")
            || msg.contains("Reading cached offsets")
            || msg.contains("API was successfully loaded")
            || matches!(level, "critical" | "fatal")
        {
            return None;
        }
    }
    Some(if retry { count } else { 0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str = "11/10/26 15:50 [API][info] ARK:SA Api V2.11\n";
    fn rounds(count: usize) -> String {
        let name = format!("{}.zip", "a".repeat(64));
        let round = format!(
            "11/10/26 15:50 [API][info] Checking for a verified local cache for {name}\n\
            11/10/26 15:50 [API][info] No verified local cache matches the current executable\n\
            11/10/26 15:50 [API][info] Downloading cache archive {name}\n\
            11/10/26 15:50 [API][warning] Cache archive {name} is unavailable or invalid. Retrying in 36 seconds.\n"
        );
        format!("{HEADER}{}", round.repeat(count))
    }

    fn sample(count: usize) -> Arc<Snapshot> {
        Arc::new(Snapshot {
            path: "same".into(),
            created: SystemTime::UNIX_EPOCH,
            text: rounds(count),
        })
    }

    #[test]
    fn api_retry_needs_new_evidence_and_a_continuous_log() {
        let start = Instant::now();
        let mut watch = CacheWatch {
            since: Some(SystemTime::now()),
            ..Default::default()
        };
        assert!(!watch.observe(sample(1), start));
        assert!(!watch.observe(sample(3), start + OBSERVE - Duration::from_secs(1)));
        assert!(!watch.observe(sample(3), start + OBSERVE));
        assert!(watch.observe(sample(4), start + OBSERVE));
        assert!(!watch.observe(sample(2), start + OBSERVE));
        assert!(watch.since.is_none());
    }

    #[test]
    fn api_retry_waits_for_new_evidence_after_a_supervisor_pause() {
        let start = Instant::now();
        let mut watch = CacheWatch::default();
        assert!(!watch.observe(sample(1), start));
        assert!(!watch.observe(sample(7), start + OBSERVE));
        assert!(!watch.observe(sample(7), start + OBSERVE + POLL));
        assert!(watch.observe(sample(8), start + OBSERVE + POLL * 2));
    }

    #[test]
    fn api_retry_rejects_late_progress_other_versions_chat_and_partial_rounds() {
        let log = rounds(3);
        assert_eq!(failures(&log), Some(3));
        for message in [
            "A verified local cache matches the current executable",
            "Reading cached offsets",
            "API was successfully loaded",
        ] {
            let text = format!("{log}11/10/26 15:55 [API][info] {message}\n");
            assert_eq!(failures(&text), None);
        }
        assert_eq!(failures(&log.replace("V2.11", "V2.12")), None);
        assert_eq!(failures(&log.replace(" [API]", " [Chat] [API]")), None);
        assert_eq!(failures(&log.replace("Cache archive a", "Cache archive b")), None);
        assert_eq!(
            failures(&log.replace("Downloading cache archive a", "Downloading cache archive b")),
            None
        );
        assert_eq!(failures(&log.replace("Downloading cache archive", "Unrelated message")), None);
        let check = log.lines().nth(1).unwrap();
        let next = rounds(1);
        let next = next.strip_prefix(HEADER).unwrap();
        assert_eq!(failures(&format!("{log}{}", next.split_once('\n').unwrap().1)), None);
        assert_eq!(failures(&format!("{log}{check}\n{next}")), None);
        assert_eq!(failures(&log.replace("No verified", "A verified")), None);
        assert_eq!(failures(&log.replace("36 seconds", "1 seconds")), None);
        let incomplete = log.rsplit_once("11/10/26").unwrap().0;
        assert_eq!(failures(incomplete), Some(0));
        assert_eq!(failures(&format!("{log}{}\n", log.lines().last().unwrap())), None);
    }

    #[test]
    fn api_fallback_is_absent_from_old_settings_and_needs_local_consent() {
        let mut server = Server {
            use_server_api: true,
            ..Server::default()
        };
        let value = serde_json::to_value(&server).unwrap();
        assert!(value.get("api_cache_fallback").is_none());
        let old: Server = serde_json::from_value(value).unwrap();
        assert!(!permitted(&old, &server, true));
        server.api_cache_fallback = true;
        let saved: Server = serde_json::from_value(serde_json::to_value(&server).unwrap()).unwrap();
        assert!(permitted(&saved, &server, true));
        server.clear_item_traits = true;
        assert!(!permitted(&server, &saved, true));
    }

    #[cfg(windows)]
    #[test]
    fn api_cache_recovery_follows_only_the_owned_child_and_holds_a_failed_start() {
        use crate::engine::tests::{spare_port, startable};
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        let (root, server) = startable("api-cache-recovery");
        let server = Server {
            endpoint: "cache".into(),
            use_server_api: true,
            api_cache_fallback: true,
            auto_start: true,
            rcon_enabled: false,
            port: spare_port(),
            ..server
        };
        let config = || Config {
            servers: vec![server.clone()],
            no_save: true,
            ..Config::default()
        };
        let engine = Engine::new(config(), false);
        let since = SystemTime::now();
        let logs = server.win64().join("logs");
        fs::create_dir_all(&logs).unwrap();
        fs::create_dir_all(marker(&server).unwrap().parent().unwrap()).unwrap();
        fs::write(server.win64().join("AsaApiLoader.exe"), "").unwrap();
        // A disposable parent waits for its loopback ping child, just as the loader waits for its game.
        fs::copy(r"C:\Windows\System32\ping.exe", server.server_exe()).unwrap();
        let mut loader = Command::new(r"C:\Windows\System32\cmd.exe")
            .current_dir(server.win64())
            .args(["/d", "/c", r".\ArkAscendedServer.exe", "-n", "20", "127.0.0.1"])
            .creation_flags(0x08000000)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let pid = loop {
            if let Some(pid) = process::find_started_by(&server.server_exe(), loader.id(), &[], |_| false) {
                break pid;
            }
            assert!(Instant::now() < deadline, "the disposable child did not start");
            thread::sleep(Duration::from_millis(50));
        };
        let path = logs.join(format!("ArkApi_{pid}_2026-11-10_15-50.log"));
        fs::write(&path, rounds(1)).unwrap();
        assert!(snapshot(&server, pid + 1, since).is_none());
        assert!(snapshot(&server, pid, since + Duration::from_secs(60)).is_none());
        let settings = server.win64().join("config.json");
        fs::write(&settings, r#"{"settings":{"StaticLogPath":"other"}}"#).unwrap();
        assert!(snapshot(&server, pid, since).is_none());
        fs::remove_file(settings).unwrap();
        let run = {
            let mut live = engine.live();
            let entry = &mut live[0];
            entry.api_mode = ApiMode::Loader;
            entry.state = State::Starting;
            entry.process = Some(Process::open(pid).unwrap());
            entry.game_seen = true;
            entry.api_watch.begin(since, Process::watch_only(loader.id()).unwrap());
            entry
                .api_watch
                .observe(snapshot(&server, pid, since).unwrap(), Instant::now() - OBSERVE);
            entry.api_watch.observe(snapshot(&server, pid, since).unwrap(), Instant::now());
            RunKey::capture(0, &server, entry)
        };
        fs::write(&path, rounds(4)).unwrap();
        assert!(!engine.recovery_safe(&server, &run), "a change after observation cancels the stop");
        engine.live()[0].adopted = true;
        engine.watch_api_cache(0, &server);
        assert!(!engine.recovery_held(&server));
        engine.live()[0].adopted = false;
        engine.live()[0].log_pos = 1;
        engine.watch_api_cache(0, &server);
        assert!(!engine.recovery_held(&server));
        engine.live()[0].log_pos = 0;
        let ready = crate::logwatch::Event::Ready.slot();
        engine.live()[0].event_counts[ready] = 1;
        engine.watch_api_cache(0, &server);
        assert!(!engine.recovery_held(&server));
        engine.live()[0].event_counts[ready] = 0;
        engine.config().servers[0].api_cache_fallback = false;
        engine.watch_api_cache(0, &server);
        assert!(!engine.recovery_held(&server));
        assert!(engine.live()[0].api_warning.is_some());
        engine.config().servers[0].api_cache_fallback = true;
        engine.live()[0].api_watch.next = None;
        fs::write(&path, rounds(5)).unwrap();
        engine.watch_api_cache(0, &server);
        assert!(engine.recovery_held(&server));
        assert!(!claim_recovery(&server));
        assert!(!loader.wait().unwrap().success());
        engine.watch_process(0, &server);
        // The replacement executable is harmless and exits immediately, before readiness.
        fs::copy(r"C:\Windows\System32\hostname.exe", server.server_exe()).unwrap();
        let until = Instant::now() + Duration::from_secs(15);
        while Instant::now() < until && engine.live()[0].api_mode != ApiMode::Bypassed {
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(engine.live()[0].api_mode, ApiMode::Bypassed);
        while Instant::now() < until && engine.state_of(0) != Some(State::Stopped) {
            engine.watch_process(0, &server);
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(engine.state_of(0), Some(State::Stopped));
        let reopened = Engine::new(config(), false);
        reopened.auto_start(0, &server);
        assert_eq!(reopened.live()[0].run_generation, 0);
        assert!(reopened.recovery_held(&server));
        assert!(reopened.live()[0].api_warning.as_deref().unwrap().contains("Keep running paused"));
        let mut opted_out = server.clone();
        opted_out.api_cache_fallback = false;
        reopened.config().servers[0] = opted_out.clone();
        reopened.watch_api_cache(0, &opted_out);
        assert!(reopened.live()[0].api_warning.is_none());
        reopened.live()[0].state = State::Running;
        reopened.watch_api_cache(0, &opted_out);
        assert!(reopened.recovery_held(&server), "an unowned run cannot clear the hold");
        reopened.live()[0].api_watch.owned = true;
        reopened.watch_api_cache(0, &opted_out);
        assert!(!reopened.recovery_held(&server));
        let path = marker(&server).unwrap();
        fs::write(&path, vec![0; MARKER.len()]).unwrap();
        clear_recovery(&server);
        assert!(path.exists());
        assert!(server.use_server_api);
        let _ = fs::remove_dir_all(root);
    }
}
