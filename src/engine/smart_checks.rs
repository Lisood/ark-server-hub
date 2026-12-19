use super::*;
use crate::checks::{self, CheckLive, Fix, Issue, Permission};
use crate::notices::Tone;

const PERIOD: Duration = Duration::from_secs(60);
const CHANGE_DELAY: Duration = Duration::from_secs(2);
/// Longest the first run waits for the earlier notices to be read back.
const LOAD_WAIT: Duration = Duration::from_secs(15);

fn due(now: Instant, last: Option<Instant>, changed: bool) -> bool {
    last.is_none_or(|last| now >= last + if changed { CHANGE_DELAY } else { PERIOD })
}

#[derive(Clone, Copy, PartialEq)]
struct Observed {
    state: State,
    run: u64,
    update: bool,
    backup: Option<Option<DateTime<Local>>>,
}

fn observed(entry: &Live) -> Observed {
    Observed {
        state: entry.state,
        run: entry.run_generation,
        update: entry.update_available,
        backup: entry.newest_backup,
    }
}

#[derive(Default)]
pub(crate) struct CheckClock {
    last: Option<Instant>,
    edits: u64,
    live: Vec<Observed>,
}

impl CheckClock {
    pub(crate) fn tick(&mut self, engine: &Engine, now: Instant) {
        let (config, facts) = {
            let config = engine.config();
            let live = engine.live();
            let edits = crate::hang::config_edits();
            let changed = edits != self.edits || live.iter().map(observed).ne(self.live.iter().copied());
            if !due(now, self.last, changed) {
                return;
            }
            self.last = Some(now);
            self.edits = edits;
            self.live.clear();
            self.live.extend(live.iter().map(observed));
            let facts = live.iter().map(|entry| CheckLive::snapshot(entry, now)).collect::<Vec<_>>();
            (config.clone(), facts)
        };
        let issues = checks::issues_for_engine(engine, &config, &facts);
        engine.publish_checks(&config, issues);
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FixResult {
    Applied,
    ConfirmRestart { index: usize, update: bool },
    ConfirmGroup(Vec<String>),
    Link(&'static str),
}

#[derive(Default)]
pub(crate) enum Confirmation<'a> {
    #[default]
    None,
    Restart {
        minutes: u32,
        reason: &'a str,
        after: After,
    },
    Group,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FixError {
    NotFound(String),
    PermissionDenied(String),
    WatchOnly(String),
    AffectsHiddenServer(String),
    RiskyDisabled(String),
    ConfirmationRequired { field: &'static str, message: String },
    Failed(String),
}

impl FixError {
    pub(crate) fn into_message(self) -> String {
        match self {
            Self::NotFound(message)
            | Self::PermissionDenied(message)
            | Self::WatchOnly(message)
            | Self::AffectsHiddenServer(message)
            | Self::RiskyDisabled(message)
            | Self::ConfirmationRequired { message, .. }
            | Self::Failed(message) => message,
        }
    }
}

#[derive(Default)]
pub(crate) struct FixAccess<'a> {
    pub(crate) enforce_tool_access: bool,
    pub(crate) confirm: Option<&'a str>,
    pub(crate) restart_auth: Option<crate::engine::bulk::RestartAuth>,
}

impl FixAccess<'_> {
    pub(crate) fn desktop() -> Self {
        Self::default()
    }
}

impl Engine {
    pub(crate) fn start_smart_checks(self: &Arc<Self>) {
        let host = Arc::downgrade(self);
        let began = Instant::now();
        let _ = thread::Builder::new().name("smart-checks".into()).spawn(move || {
            let mut clock = CheckClock::default();
            while let Some(engine) = host.upgrade() {
                let now = Instant::now();
                // An earlier run's notices first, so a condition still true isn't news again; a stalled drive holds checks up only so long.
                if !lock(&engine.notices).loading() || now >= began + LOAD_WAIT {
                    clock.tick(&engine, now);
                }
                drop(engine);
                thread::sleep(Duration::from_secs(1));
            }
        });
    }

    /// For a preview's bell: the findings only, as a preview keeps no notices of its own.
    #[cfg(feature = "desktop")]
    pub(crate) fn check_once(&self) {
        let now = Instant::now();
        let (config, facts) = {
            let config = self.config();
            let facts: Vec<_> = self.live().iter().map(|entry| CheckLive::snapshot(entry, now)).collect();
            (config.clone(), facts)
        };
        *lock(&self.check_issues) = checks::issues_for_engine(self, &config, &facts).into();
    }

    pub(crate) fn check_issues(&self) -> Arc<[Issue]> {
        lock(&self.check_issues).clone()
    }

    #[cfg(test)]
    pub(crate) fn set_check_issues_for_test(&self, issues: Vec<Issue>) {
        *lock(&self.check_issues) = issues.into();
    }

    /// Snapshots and refreshes smart-check issues without holding locks across disk reads.
    pub(crate) fn refresh_check_issues(&self) -> Arc<[Issue]> {
        let now = Instant::now();
        let (config, facts) = {
            let config = self.config();
            let facts: Vec<_> = self.live().iter().map(|entry| CheckLive::snapshot(entry, now)).collect();
            (config.clone(), facts)
        };
        let issues: Arc<[Issue]> = checks::issues_for_engine(self, &config, &facts).into();
        *lock(&self.check_issues) = issues.clone();
        issues
    }

    fn publish_checks(&self, config: &Config, issues: Vec<Issue>) {
        let mut current = lock(&self.check_issues);
        let changed = current.as_ref() != issues;
        if changed {
            *current = issues.clone().into();
        }
        drop(current);

        let failing: HashSet<_> = issues.iter().take(crate::notices::KEPT).map(|issue| issue.id.as_str()).collect();
        // A failure streak of a server that was removed has nothing left to clear it.
        let gone = |key: &str| {
            key.strip_prefix(FAILURE_PREFIX)
                .and_then(|rest| rest.split_once(':'))
                .is_some_and(|(_, endpoint)| !config.servers.iter().any(|server| server.endpoint == endpoint))
        };
        let stale: Vec<_> = lock(&self.notices)
            .keys()
            .filter(|key| key.strip_prefix(checks::NOTICE_PREFIX).is_some_and(|id| !failing.contains(id)) || gone(key))
            .map(str::to_owned)
            .collect();
        for key in stale {
            self.settle_notice(&key);
        }
        for issue in issues.iter().take(crate::notices::KEPT).rev() {
            let key = format!("{}{id}", checks::NOTICE_PREFIX, id = issue.id);
            let server = issue.servers.first().and_then(|&index| config.servers.get(index));
            let tone = match issue.level {
                checks::Level::Problem => Tone::Bad,
                checks::Level::Advice => Tone::Info,
            };
            self.raise_notice(&key, server, tone, &issue.text);
        }
        #[cfg(feature = "desktop")]
        if changed {
            crate::ui::redraw::wake();
        }
    }

    /// Resolve stable endpoints only at the point they are used. Numeric legacy API aliases are not endpoints.
    pub(crate) fn check_target(&self, endpoint: &str) -> Result<usize, String> {
        self.config()
            .servers
            .iter()
            .position(|server| server.endpoint == endpoint)
            .ok_or_else(|| LIST_MOVED.into())
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn check_restart_count(&self, endpoints: &[String]) -> usize {
        self.check_restart_targets(endpoints).map_or(0, |group| group.len())
    }

    fn check_restart_targets<'a>(&self, endpoints: &'a [String]) -> Result<Vec<(usize, Option<&'a str>)>, String> {
        let issues = self.check_issues();
        let config = self.config();
        let live = self.live();
        let mut group = Vec::new();
        for endpoint in endpoints {
            let index = config
                .servers
                .iter()
                .position(|server| &server.endpoint == endpoint)
                .ok_or(LIST_MOVED)?;
            if live.get(index).is_some_and(|entry| entry.state == State::Running)
                && issues
                    .iter()
                    .any(|issue| matches!(&issue.fix, Some(Fix::Restart(id)) if id == endpoint))
            {
                group.push((index, Some(endpoint.as_str())));
            }
        }
        Ok(group)
    }

    /// The host checks the manual action's permission before reading or changing the target.
    /// Desktop callers use `FixAccess::desktop()`; remote/API callers use `apply_check_fix_with_access`
    /// to enforce per-server `ToolAccess` and the risky-action gate.
    pub(crate) fn apply_check_fix(
        self: &Arc<Self>,
        fix: &Fix,
        allows: impl FnOnce(Permission) -> bool,
        confirmation: Confirmation<'_>,
    ) -> Result<FixResult, String> {
        self.apply_check_fix_with_access(fix, allows, confirmation, FixAccess::desktop())
            .map_err(FixError::into_message)
    }

    /// Applies a smart-check fix while enforcing permission sets, per-server `ToolAccess`, and
    /// risky-action / explicit confirmation gates when `access.enforce_tool_access` is enabled.
    pub(crate) fn apply_check_fix_with_access(
        self: &Arc<Self>,
        fix: &Fix,
        allows: impl FnOnce(Permission) -> bool,
        confirmation: Confirmation<'_>,
        access: FixAccess<'_>,
    ) -> Result<FixResult, FixError> {
        if fix.permission().is_some_and(|permission| !allows(permission)) {
            return Err(FixError::PermissionDenied("This action is not allowed".into()));
        }
        if access.enforce_tool_access {
            self.enforce_fix_access(fix, &confirmation, access.confirm)?;
        }
        match fix {
            Fix::GetRuntime => return Ok(FixResult::Link(checks::RUNTIME_LINK)),
            Fix::SetupSteamCmd => self.setup_steamcmd(|_| {}),
            Fix::Install(endpoint) => self.update_for_check(endpoint, access.restart_auth).map_err(FixError::Failed)?,
            Fix::Update(endpoint) | Fix::Restart(endpoint) => {
                let index = self.check_target(endpoint).map_err(FixError::NotFound)?;
                let update = matches!(fix, Fix::Update(_));
                if let Confirmation::Restart { minutes, reason, after } = confirmation {
                    self.stop_by_user_as(index, Some(endpoint), minutes, reason, after, access.restart_auth)
                        .map_err(FixError::Failed)?;
                } else if !update || self.state_of(index) == Some(State::Running) {
                    return Ok(FixResult::ConfirmRestart { index, update });
                } else {
                    self.update_for_check(endpoint, access.restart_auth).map_err(FixError::Failed)?;
                }
            }
            Fix::RestartNeeded(endpoints) => {
                if !matches!(confirmation, Confirmation::Group) {
                    return Ok(FixResult::ConfirmGroup(endpoints.clone()));
                }
                let targets = self.check_restart_targets(endpoints).map_err(FixError::Failed)?;
                self.restart_group_as(targets, false, access.restart_auth);
            }
            Fix::NewPassword(endpoint) => {
                let mut created = false;
                self.edit_server(endpoint, |config, index, entry| {
                    require_stopped(entry)?;
                    let password = &mut config.servers[index].rcon_password;
                    if password.is_empty() {
                        *password = crate::config::random_password();
                        created = true;
                    }
                    Ok(created)
                })
                .map_err(FixError::Failed)?;
                if created {
                    self.toast("A new admin password was created");
                }
            }
            Fix::NewPorts(endpoint) => self.fix_ports(endpoint).map_err(FixError::Failed)?,
        }
        Ok(FixResult::Applied)
    }

    pub(crate) fn enforce_fix_access(&self, fix: &Fix, confirmation: &Confirmation<'_>, confirm: Option<&str>) -> Result<(), FixError> {
        let config = self.config();
        let allow_risky = config.cli_allow_risky;
        match fix {
            Fix::GetRuntime | Fix::SetupSteamCmd => {}
            Fix::Install(endpoint)
            | Fix::NewPassword(endpoint)
            | Fix::NewPorts(endpoint)
            | Fix::Update(endpoint)
            | Fix::Restart(endpoint) => {
                let server = config
                    .servers
                    .iter()
                    .find(|server| !endpoint.is_empty() && server.endpoint == *endpoint)
                    .ok_or_else(|| FixError::NotFound(LIST_MOVED.into()))?;
                if !crate::ipc::visible(server) {
                    return Err(FixError::NotFound("Profile not found".into()));
                }
                if !crate::ipc::controls(server) {
                    return Err(FixError::WatchOnly("This server is set to Watch only.".into()));
                }
                if matches!(fix, Fix::Update(_) | Fix::Restart(_)) && matches!(confirmation, Confirmation::Restart { minutes: 0, .. }) {
                    if !allow_risky {
                        return Err(FixError::RiskyDisabled("Risky actions are disabled in App settings.".into()));
                    }
                    if confirm != Some(endpoint.as_str()) {
                        return Err(FixError::ConfirmationRequired {
                            field: "confirm",
                            message: "Set confirm to the server id for a zero-minute restart.".into(),
                        });
                    }
                }
            }
            Fix::RestartNeeded(endpoints) => {
                if endpoints.is_empty() {
                    return Err(FixError::Failed("No servers need a restart".into()));
                }
                for endpoint in endpoints {
                    let server = config
                        .servers
                        .iter()
                        .find(|server| !endpoint.is_empty() && server.endpoint == *endpoint)
                        .ok_or_else(|| FixError::NotFound(LIST_MOVED.into()))?;
                    if !crate::ipc::visible(server) {
                        return Err(FixError::AffectsHiddenServer(crate::ipc::AFFECTS_HIDDEN_SERVER.into()));
                    }
                    if !crate::ipc::controls(server) {
                        return Err(FixError::WatchOnly("This action affects a server set to Watch only.".into()));
                    }
                }
                if !allow_risky {
                    return Err(FixError::RiskyDisabled("Risky actions are disabled in App settings.".into()));
                }
            }
        }
        Ok(())
    }

    fn update_for_check(self: &Arc<Self>, endpoint: &str, auth: Option<crate::engine::bulk::RestartAuth>) -> Result<(), String> {
        let index = self.check_target(endpoint)?;
        self.update_as_authorized(index, Some(endpoint), false, None, auth)
            .map(drop)
            .map_err(|error| if self.names(index, endpoint) { error } else { LIST_MOVED.into() })
    }

    fn fix_ports(self: &Arc<Self>, endpoint: &str) -> Result<(), String> {
        let (game, rcon) = {
            let mut config = self.config();
            let index = config
                .servers
                .iter()
                .position(|server| server.endpoint == endpoint)
                .ok_or(LIST_MOVED)?;
            // Live is let go before the port probes, as the legacy desktop did, so status reads and stops never wait on them.
            let (busy, own) = {
                let live = self.live();
                let entry = live.get(index).ok_or(LIST_MOVED)?;
                require_stopped(entry)?;
                let busy: Vec<_> = live.iter().filter_map(Live::active_binds).flat_map(bound_ports).collect();
                (busy, entry.active_binds().into_iter().flat_map(bound_ports).collect::<Vec<_>>())
            };
            let (game, rcon, udp) = config.new_ports_for(index, &busy, &own);
            let server = &mut config.servers[index];
            if (server.port, server.rcon_port, server.udp_port) == (game, rcon, udp) {
                return Ok(());
            }
            (server.port, server.rcon_port, server.udp_port) = (game, rcon, udp);
            (game, rcon)
        };
        self.save_soon();
        self.toast(format!("Now on game port {game} and console port {rcon}"));
        Ok(())
    }
}

fn require_stopped(entry: &Live) -> Result<(), String> {
    if entry.state != State::Stopped {
        return Err("Stop the server first".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smart_check_clock_has_a_minute_interval_and_coalesces_changes() {
        let start = Instant::now();
        assert!(due(start, None, false));
        assert!(!due(start + Duration::from_secs(59), Some(start), false));
        assert!(due(start + PERIOD, Some(start), false));
        assert!(!due(start + Duration::from_secs(1), Some(start), true));
        assert!(due(start + CHANGE_DELAY, Some(start), true));
    }

    #[test]
    fn smart_check_without_a_window_keeps_one_notice_until_fixed_or_removed() {
        let root = crate::paths::own_dir("smart-check-host");
        let server = Server {
            name: "Island".into(),
            endpoint: "island".into(),
            folder: root.0.join("server").to_string_lossy().into_owned(),
            backup_minutes: 60,
            ..Server::default()
        };
        let engine = Engine::new(
            Config {
                servers: vec![server.clone()],
                web_enabled: true,
                ..Config::default()
            },
            false,
        );
        let mut clock = CheckClock::default();
        let start = Instant::now();
        let key_notice = |key| lock(&engine.notices).list().iter().find(|notice| notice.key == key).cloned();
        engine.raise_notice("other:kept", None, Tone::Info, "Other condition");
        clock.tick(&engine, start);
        let first = key_notice("check:install:island").unwrap();
        assert_eq!(first.tone, Tone::Bad);
        assert_eq!(first.text, "Island isn't installed yet");
        clock.tick(&engine, start + PERIOD);
        assert_eq!(key_notice("check:install:island").unwrap().id, first.id);
        assert_eq!(lock(&engine.notices).keys().filter(|key| *key == "check:install:island").count(), 1);

        engine.config().web_enabled = false;
        engine.live()[0].state = State::Installing;
        clock.tick(&engine, start + PERIOD + Duration::from_secs(1));
        assert!(key_notice("check:web-password").is_some());
        assert!(key_notice("check:install:island").is_some());
        clock.tick(&engine, start + PERIOD + CHANGE_DELAY);
        assert!(key_notice("check:web-password").is_none());
        assert!(key_notice("check:install:island").is_none());

        std::fs::create_dir_all(server.win64()).unwrap();
        std::fs::write(server.server_exe(), "").unwrap();
        {
            let mut live = engine.live();
            live[0].state = State::Running;
            live[0].started = Some(start);
            live[0].newest_backup = Some(None);
            live[0].update_available = true;
        }
        clock.tick(&engine, start + Duration::from_secs(3 * 60 * 60));
        assert!(key_notice("check:install:island").is_none());
        assert_eq!(key_notice("check:update:island").unwrap().tone, Tone::Info);
        assert!(key_notice("check:backup-overdue:island").unwrap().text.contains("with no backup"));
        engine.fail_once("island", START, "Didn't start: test");
        assert!(key_notice("failure:start:island").is_some());
        engine.config().servers.clear();
        engine.live().clear();
        clock.tick(&engine, start + Duration::from_secs(3 * 60 * 60) + CHANGE_DELAY);
        assert!(key_notice("check:update:island").is_none());
        assert!(key_notice("check:backup-overdue:island").is_none());
        assert!(
            key_notice("failure:start:island").is_none(),
            "a removed server's failure streak goes too"
        );
        assert!(key_notice("other:kept").is_some());
        assert!(engine.check_issues().iter().all(|issue| !issue.id.ends_with(":island")));
    }

    #[test]
    fn smart_check_worker_runs_without_a_window_and_never_names_a_check_by_typed_text() {
        let root = crate::paths::own_dir("smart-check-worker");
        let server = Server {
            name: "Island".into(),
            endpoint: "island".into(),
            folder: root.0.join("server").to_string_lossy().into_owned(),
            extra_args: "?Port=https://discord.com/api/webhooks/1/SECRET".into(),
            ..Server::default()
        };
        std::fs::create_dir_all(server.win64()).unwrap();
        std::fs::write(server.server_exe(), "").unwrap();
        let engine = Engine::new(
            Config {
                servers: vec![server],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        engine.start_smart_checks();
        let deadline = Instant::now() + Duration::from_secs(10);
        while engine.check_issues().is_empty() && Instant::now() < deadline {
            thread::yield_now();
        }
        let issues = engine.check_issues();
        assert!(issues.iter().any(|issue| issue.id.starts_with("invalid-port:")), "{issues:?}");
        assert!(issues.iter().all(|issue| !issue.id.contains("SECRET")));
        assert!(lock(&engine.notices).keys().all(|key| !key.contains("SECRET")));
    }

    #[test]
    fn smart_check_fix_outlives_the_caller_and_matches_the_desktop_port_fix() {
        let root = crate::paths::own_dir("smart-check-save");
        let server = |endpoint: &str, port| Server {
            endpoint: endpoint.into(),
            name: endpoint.into(),
            port,
            rcon_port: port + 2000,
            ..Server::default()
        };
        let mut island = server("island", 29500);
        island.udp_port = Some(island.port);
        std::fs::create_dir_all(&root.0).unwrap();
        island.folder = root.0.join("island").to_string_lossy().into_owned();
        std::fs::create_dir_all(island.win64()).unwrap();
        std::fs::write(island.server_exe(), "").unwrap();
        let other = server("other", 29510);
        let config = Config {
            servers: vec![island, other.clone()],
            ..Config::default()
        };
        let engine = Engine::new(config, false);
        CheckClock::default().tick(&engine, Instant::now());
        let fix = engine
            .check_issues()
            .iter()
            .find(|issue| issue.id == "own-udp:island")
            .unwrap()
            .fix
            .clone()
            .unwrap();

        engine.config().servers.reverse();
        engine.live().reverse();
        // The legacy desktop applied these three values to the selected stopped profile.
        let expected = engine.config().new_ports_for(1, &engine.running_ports(), &[]);
        let target = root.0.join("config.json");
        engine.use_test_settings_target(&target);
        let blocked = lock(&engine.save_lock);
        let caller = engine.clone();
        assert_eq!(
            caller.apply_check_fix(&fix, |p| p == Permission::Configure, Confirmation::None),
            Ok(FixResult::Applied)
        );
        assert!(engine.saver_busy.load(Ordering::SeqCst));
        assert!(!target.exists());
        drop(caller);
        drop(blocked);
        let deadline = Instant::now() + Duration::from_secs(10);
        while engine.saver_busy.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::yield_now();
        }
        let saved: Config = serde_json::from_slice(&std::fs::read(target).unwrap()).unwrap();
        assert_eq!(
            (saved.servers[0].port, saved.servers[0].rcon_port, saved.servers[0].udp_port),
            (other.port, other.rcon_port, other.udp_port)
        );
        let server = &saved.servers[1];
        assert_eq!(server.endpoint, "island");
        assert_eq!((server.port, server.rcon_port, server.udp_port), expected);
        engine.config().servers.pop();
        engine.live().pop();
        assert_eq!(engine.apply_check_fix(&fix, |_| true, Confirmation::None), Err(LIST_MOVED.into()));
    }

    #[test]
    fn smart_check_fixes_require_the_manual_permission() {
        use Permission::{Configure, ConfigureCredentials, Host, Operate};
        let endpoint = || "island".to_owned();
        let engine = Engine::new(
            Config {
                servers: vec![Server {
                    endpoint: endpoint(),
                    ..Server::default()
                }],
                ..Config::default()
            },
            false,
        );
        let cases = [
            (Fix::Install(endpoint()), Host),
            (Fix::Update(endpoint()), Operate),
            (Fix::Restart(endpoint()), Operate),
            (Fix::RestartNeeded(vec![endpoint()]), Operate),
            (Fix::NewPassword(endpoint()), ConfigureCredentials),
            (Fix::NewPorts(endpoint()), Configure),
            (Fix::SetupSteamCmd, Host),
        ];
        for (fix, needed) in cases {
            assert_eq!(fix.permission(), Some(needed));
            let error = engine
                .apply_check_fix(&fix, |permission| permission != needed, Confirmation::None)
                .unwrap_err();
            assert_eq!(error, "This action is not allowed");
        }
        assert_eq!(Fix::GetRuntime.permission(), None);
        assert_eq!(
            engine.apply_check_fix(&Fix::GetRuntime, |_| panic!("a link needs no permission"), Confirmation::None),
            Ok(FixResult::Link(checks::RUNTIME_LINK))
        );
    }

    #[test]
    fn smart_check_fix_with_access_enforces_tool_access_and_risky_gates() {
        let engine = Engine::new(
            Config {
                cli_allow_risky: false,
                no_save: true,
                servers: vec![
                    Server {
                        name: "Hidden".into(),
                        endpoint: "hidden".into(),
                        tool_access: 0,
                        ..Server::default()
                    },
                    Server {
                        name: "Watch".into(),
                        endpoint: "watch".into(),
                        tool_access: 1,
                        ..Server::default()
                    },
                    Server {
                        name: "Control".into(),
                        endpoint: "control".into(),
                        tool_access: 2,
                        ..Server::default()
                    },
                ],
                ..Config::default()
            },
            false,
        );
        let enforced = || FixAccess {
            enforce_tool_access: true,
            confirm: None,
            restart_auth: None,
        };

        assert!(matches!(
            engine.apply_check_fix_with_access(&Fix::NewPassword("hidden".into()), |_| true, Confirmation::None, enforced()),
            Err(FixError::NotFound(_))
        ));
        assert!(matches!(
            engine.apply_check_fix_with_access(&Fix::NewPassword("watch".into()), |_| true, Confirmation::None, enforced()),
            Err(FixError::WatchOnly(_))
        ));
        assert_eq!(
            engine.apply_check_fix_with_access(&Fix::NewPassword("control".into()), |_| true, Confirmation::None, enforced()),
            Ok(FixResult::Applied)
        );
        assert!(!engine.config().servers[2].rcon_password.is_empty());

        // Zero-minute restart requires cli_allow_risky and matching confirm.
        engine.live()[2].state = State::Running;
        let zero = || Confirmation::Restart {
            minutes: 0,
            reason: "",
            after: After::Restart,
        };
        assert!(matches!(
            engine.apply_check_fix_with_access(&Fix::Restart("control".into()), |_| true, zero(), enforced()),
            Err(FixError::RiskyDisabled(_))
        ));
        engine.config().cli_allow_risky = true;
        assert!(matches!(
            engine.apply_check_fix_with_access(&Fix::Restart("control".into()), |_| true, zero(), enforced()),
            Err(FixError::ConfirmationRequired { field: "confirm", .. })
        ));
        assert_eq!(
            engine.apply_check_fix_with_access(
                &Fix::Restart("control".into()),
                |_| true,
                zero(),
                FixAccess {
                    enforce_tool_access: true,
                    confirm: Some("control"),
                    restart_auth: None,
                },
            ),
            Ok(FixResult::Applied)
        );

        // Group restart refuses hidden/watch peers and requires cli_allow_risky.
        assert!(matches!(
            engine.apply_check_fix_with_access(
                &Fix::RestartNeeded(vec!["control".into(), "hidden".into()]),
                |_| true,
                Confirmation::Group,
                enforced(),
            ),
            Err(FixError::AffectsHiddenServer(_))
        ));
        assert!(matches!(
            engine.apply_check_fix_with_access(
                &Fix::RestartNeeded(vec!["control".into(), "watch".into()]),
                |_| true,
                Confirmation::Group,
                enforced(),
            ),
            Err(FixError::WatchOnly(_))
        ));
        engine.config().cli_allow_risky = false;
        assert!(matches!(
            engine.apply_check_fix_with_access(
                &Fix::RestartNeeded(vec!["control".into()]),
                |_| true,
                Confirmation::Group,
                enforced(),
            ),
            Err(FixError::RiskyDisabled(_))
        ));
    }

    #[test]
    fn stopped_install_and_update_fixes_recheck_operator_before_work() {
        let engine = Engine::new(
            Config {
                no_save: true,
                servers: vec![Server {
                    endpoint: "stopped".into(),
                    ..Server::default()
                }],
                ..Config::default()
            },
            false,
        );
        for fix in [Fix::Install("stopped".into()), Fix::Update("stopped".into())] {
            let auth = crate::engine::bulk::RestartAuth::new("operator", "op1", vec!["operate"], || Err("revoked".into()), None);
            let access = FixAccess {
                restart_auth: Some(auth),
                ..Default::default()
            };
            let result = engine.apply_check_fix_with_access(&fix, |_| true, Confirmation::None, access);
            assert!(matches!(result, Err(FixError::Failed(ref reason)) if reason == "revoked"));
            assert_eq!(engine.state_of(0), Some(State::Stopped));
        }
    }

    #[test]
    fn failed_restart_fix_clears_registered_restart_auth() {
        let engine = Engine::new(
            Config {
                no_save: true,
                servers: vec![Server {
                    name: "Stopped".into(),
                    endpoint: "stopped".into(),
                    tool_access: 2,
                    ..Server::default()
                }],
                ..Config::default()
            },
            false,
        );
        let auth = crate::engine::bulk::RestartAuth::new("operator", "op1", vec!["operate"], || Ok(()), None);
        let result = engine.apply_check_fix_with_access(
            &Fix::Restart("stopped".into()),
            |_| true,
            Confirmation::Restart {
                minutes: 5,
                reason: "",
                after: After::Restart,
            },
            FixAccess {
                enforce_tool_access: false,
                confirm: None,
                restart_auth: Some(auth),
            },
        );
        assert!(matches!(result, Err(FixError::Failed(_))));
        assert!(
            engine.peek_restart_auth("stopped").is_none(),
            "failed restart must not leave stale RestartAuth registered"
        );
    }
}
