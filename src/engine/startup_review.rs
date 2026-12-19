//! Local launch evidence, independent of the load predictor's mod-dependent cache.
use super::*;
use chrono::TimeZone;
use serde::{Deserialize, Serialize};
use std::hash::{BuildHasher, DefaultHasher, Hash, Hasher, RandomState};
use std::io::Read;

const LIMIT: u64 = 4 << 20;
const RATES: [&str; 6] = [
    "XPMultiplier",
    "HarvestAmountMultiplier",
    "TamingSpeedMultiplier",
    "BabyMatureSpeedMultiplier",
    "EggHatchSpeedMultiplier",
    "BabyCuddleIntervalMultiplier",
];

fn identity(server: &Server) -> u64 {
    // This key survives Hub and Rust upgrades. Lengths keep field boundaries unambiguous.
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    for field in [&server.endpoint, &server.folder, &server.map] {
        digest.update(&(field.len() as u64).to_le_bytes());
        digest.update(field.as_bytes());
    }
    u64::from_le_bytes(digest.finish().as_ref()[..8].try_into().unwrap())
}

fn legacy_identity(server: &Server) -> u64 {
    let mut hasher = DefaultHasher::new();
    (&server.endpoint, &server.folder, &server.map).hash(&mut hasher);
    hasher.finish()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Mod {
    id: u64,
    passive: bool,
    dev: bool,
    file: Option<u64>,
}

fn resolved(line: &str) -> Vec<Mod> {
    launch::resolved_mods(line)
        .into_iter()
        .map(|m| Mod {
            id: m.id,
            passive: m.passive,
            dev: m.dev,
            file: None,
        })
        .collect()
}

fn mod_changes(old: &[Mod], new: &[Mod]) -> Vec<String> {
    let by_id = |items: &[Mod]| {
        items
            .iter()
            .enumerate()
            .map(|(i, m)| (m.id, i))
            .collect::<std::collections::HashMap<_, _>>()
    };
    let (a, b) = (by_id(old), by_id(new));
    let mut changes = Vec::new();
    if old.iter().any(|m| !m.passive) && new.iter().all(|m| m.passive) {
        changes.push("No active mods remain".to_owned());
    }
    for m in old {
        let Some(&i) = b.get(&m.id) else {
            changes.push(format!("Removed mod {}", m.id));
            continue;
        };
        let n = &new[i];
        if n.passive != m.passive {
            changes.push(format!("Mod {} is now {}", m.id, if n.passive { "passive" } else { "active" }));
        }
        if n.dev != m.dev {
            changes.push(format!(
                "Mod {} changed to the {} version",
                m.id,
                if n.dev { "development" } else { "release" }
            ));
        }
        if let (Some(before), Some(after)) = (m.file, n.file) {
            if before != after {
                changes.push(format!("Mod {} file {before} → {after}", m.id));
            }
        }
    }
    for m in new.iter().filter(|m| !a.contains_key(&m.id)) {
        changes.push(format!("Added mod {}", m.id));
    }
    if old
        .iter()
        .map(|m| m.id)
        .filter(|id| b.contains_key(id))
        .ne(new.iter().map(|m| m.id).filter(|id| a.contains_key(id)))
    {
        changes.push("Relative order of retained mods changed".into());
    }
    changes
}

type PluginVersions = std::collections::BTreeMap<String, (bool, String)>;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Inputs {
    #[serde(default)]
    install: Option<crate::paths::FileId>,
    mode: ApiMode,
    api_version: Option<String>,
    plugins: Option<PluginVersions>,
    depot: Option<u64>,
    build: Option<u64>,
    mods: Vec<Mod>,
    rates: [Option<f64>; RATES.len()],
    game_port: u16,
    rcon: Option<u16>,
    max_players: u32,
}

impl Inputs {
    fn proposed(server: &Server, line: &str, mode: ApiMode) -> Self {
        let effective = launch::effective_line(line, server);
        Self {
            install: crate::paths::FileId::directory(server.folder.as_ref()).ok(),
            mode,
            api_version: None,
            plugins: None,
            depot: None,
            build: None,
            mods: resolved(line),
            rates: [None; RATES.len()],
            game_port: effective.port,
            rcon: effective.rcon_enabled.then_some(effective.rcon_port),
            max_players: server.max_players,
        }
    }

    pub(super) fn capture(server: &Server, line: &str, mode: ApiMode, plugins: Option<PluginVersions>) -> Self {
        let mut inputs = Self::proposed(server, line, mode);
        let version = server.api_version.trim();
        if plugins.is_some() && !version.is_empty() && version.len() <= 32 && version.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
            inputs.api_version = Some(version.to_owned());
        }
        inputs.plugins = plugins;
        if let Some(release) = crate::steam::installed_release(server.folder.as_ref()) {
            inputs.build = release.build.parse().ok();
            inputs.depot = release.depot.parse().ok();
        } else {
            inputs.build = crate::steam::installed_build(server.folder.as_ref()).and_then(|n| n.parse().ok());
        }
        let dir = server.ini_dir();
        if let (Ok(user), Ok(game)) = (
            crate::ini::read_existing(&dir.join("GameUserSettings.ini")),
            crate::ini::read_existing(&dir.join("Game.ini")),
        ) {
            inputs.rates = RATES.map(|key| crate::dynamic::usual_value(&user, &game, key));
        }
        inputs
    }

    fn compare(&self, other: &Self) -> Vec<String> {
        let mut lines = mod_changes(&self.mods, &other.mods);
        if self.mode != other.mode {
            lines.push(format!("ArkAPI mode {:?} → {:?}", self.mode, other.mode));
        }
        if let (Some(a), Some(b)) = (&self.api_version, &other.api_version) {
            if a != b {
                lines.push(format!("Configured ArkAPI version {a} → {b}"));
            }
        }
        if let (Some(a), Some(b)) = (&self.plugins, &other.plugins) {
            for (name, before) in a {
                let Some(after) = b.get(name) else {
                    lines.push(format!("{name} left the managed plugin list"));
                    continue;
                };
                if before.0 != after.0 {
                    lines.push(format!("Plugin {name} {}", if after.0 { "enabled" } else { "disabled" }));
                }
                if !before.1.is_empty() && !after.1.is_empty() && before.1 != after.1 {
                    lines.push(format!("Plugin {name} {} → {}", before.1, after.1));
                }
            }
            for name in b.keys().filter(|name| !a.contains_key(*name)) {
                lines.push(format!("New managed plugin {name}"));
            }
        }
        if let (Some(a), Some(b)) = (self.depot, other.depot) {
            if a != b {
                lines.push(format!("Depot manifest {a} → {b}"));
            }
        }
        if self.game_port != other.game_port {
            lines.push(format!("Game port {} → {}", self.game_port, other.game_port));
        }
        if self.rcon != other.rcon {
            let rcon = |port: Option<u16>| port.map_or_else(|| "off".to_owned(), |p| p.to_string());
            lines.push(format!("RCON {} → {}", rcon(self.rcon), rcon(other.rcon)));
        }
        if self.max_players != other.max_players {
            lines.push(format!("Profile player limit {} → {}", self.max_players, other.max_players));
        }
        if let (Some(a), Some(b)) = (self.build, other.build) {
            if a != b {
                lines.push(format!("Game build {a} → {b}"));
            }
        }
        for (i, key) in RATES.iter().enumerate() {
            if self.rates[i] != other.rates[i] {
                let show = |n: Option<f64>| n.map_or_else(|| "unknown or unset".into(), |n| n.to_string());
                lines.push(format!("{key} {} → {}", show(self.rates[i]), show(other.rates[i])));
            }
        }
        lines
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Attempt {
    key: u64,
    id: u64,
    at: i64,
    process: Option<(u32, Option<u64>)>,
    #[serde(default)]
    console_answered: bool,
    #[serde(default)]
    empty_once: bool,
    ready: bool,
    inputs: Inputs,
}
impl Attempt {
    fn normal(&self) -> bool {
        self.ready && !self.empty_once && self.process.is_some() && matches!(self.inputs.mode, ApiMode::Direct | ApiMode::Loader)
    }
    fn time(&self) -> String {
        Local
            .timestamp_opt(self.at, 0)
            .single()
            .map_or_else(|| "unknown time".into(), |time| time.format("%Y-%m-%d %H:%M:%S").to_string())
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Book {
    version: u8,
    next: u64,
    runs: VecDeque<Attempt>,
}

impl Book {
    fn insert(&mut self, key: u64, inputs: Inputs) -> u64 {
        self.next = self.next.wrapping_add(1);
        self.runs.push_front(Attempt {
            key,
            id: self.next,
            at: Local::now().timestamp(),
            process: None,
            console_answered: false,
            empty_once: false,
            ready: false,
            inputs,
        });
        self.trim(key);
        self.next
    }

    fn trim(&mut self, key: u64) {
        let (mut total, mut successes) = (0, 0);
        self.runs.retain(|r| {
            if r.key != key {
                return true;
            }
            total += 1;
            if r.normal() {
                successes += 1;
            }
            total <= 5 || (r.normal() && successes <= 2)
        });
        self.runs.truncate(1024);
    }

    fn ready(&mut self, key: u64, id: u64, files: Option<&std::collections::HashMap<u64, u64>>) -> bool {
        let Some(r) = self.runs.iter_mut().find(|r| r.key == key) else {
            return false;
        };
        if r.id != id || r.ready || r.process.is_none() {
            return false;
        }
        for m in &mut r.inputs.mods {
            m.file = files.and_then(|f| f.get(&m.id)).copied().filter(|id| *id != 0);
        }
        r.ready = true;
        // A failed start on a replacement installation must not disarm the mod hold.
        if r.normal() {
            if let Some(current) = r.inputs.install.clone() {
                self.runs
                    .retain(|run| run.key != key || run.inputs.install.as_ref() == Some(&current));
            }
        }
        self.trim(key);
        true
    }
}

pub(super) struct History {
    path: Option<PathBuf>,
    book: Mutex<Book>,
    writer: Mutex<()>,
    unavailable: std::sync::atomic::AtomicBool,
}

impl History {
    #[cfg(test)]
    fn open(path: Option<PathBuf>) -> Self {
        Self::open_for_servers(path, &[])
    }

    pub(super) fn open_for_servers(path: Option<PathBuf>, servers: &[Server]) -> Self {
        let mut unavailable = false;
        let mut book = path
            .as_ref()
            .and_then(|path| {
                let file = match fs::File::open(path) {
                    Ok(file) => file,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
                    Err(_) => {
                        unavailable = true;
                        return None;
                    }
                };
                unavailable = true;
                if file.metadata().ok()?.len() > LIMIT {
                    return None;
                }
                let mut data: Book = serde_json::from_reader(file.take(LIMIT)).ok()?;
                if !matches!(data.version, 1 | 2) || data.runs.len() > 1024 {
                    return None;
                }
                if data.version == 1 {
                    let keys: std::collections::HashMap<_, _> = servers.iter().map(|s| (legacy_identity(s), identity(s))).collect();
                    for run in &mut data.runs {
                        if let Some(key) = keys.get(&run.key) {
                            run.key = *key;
                        }
                    }
                    data.version = 2;
                }
                unavailable = false;
                Some(data)
            })
            .unwrap_or(Book {
                version: 2,
                next: 0,
                runs: VecDeque::new(),
            });
        // Chart history can outlive a lost, unwritable or restored journal.
        // Start a fresh sequence on each Hub run, leaving room in SQLite's signed integer.
        book.next = RandomState::new().hash_one(std::time::SystemTime::now()) & ((1_u64 << 62) - 1);
        // Leave unreadable and future-format journals untouched.
        Self {
            path: path.filter(|_| !unavailable),
            book: Mutex::new(book),
            writer: Mutex::new(()),
            unavailable: unavailable.into(),
        }
    }

    fn save(&self) {
        let Some(path) = &self.path else { return };
        let _turn = lock(&self.writer);
        let mut data = lock(&self.book).clone();
        let result = (|| -> io::Result<()> {
            loop {
                let bytes = serde_json::to_vec(&data)?;
                if bytes.len() as u64 <= LIMIT {
                    if let Some(dir) = path.parent() {
                        fs::create_dir_all(dir)?;
                    }
                    return atomic_write(path, &bytes);
                }
                data.runs.truncate(data.runs.len() / 2);
            }
        })();
        self.unavailable.store(result.is_err(), std::sync::atomic::Ordering::Release);
    }

    pub(super) fn spawned(&self, id: u64, inputs: Inputs, process: (u32, Option<u64>)) {
        let mut book = lock(&self.book);
        let Some(r) = book.runs.iter_mut().find(|r| r.id == id && r.process.is_none()) else {
            return;
        };
        r.inputs = inputs;
        r.process = Some(process);
        drop(book);
        self.save();
    }
}

impl Engine {
    /// A replayed log, guessed line, PID alone or an older attempt cannot reattach.
    pub(crate) fn reattach_review(&self, server: &Server, process: (u32, u64), line: &str, mode: ApiMode) -> Option<u64> {
        let key = identity(server);
        let install = crate::paths::FileId::directory(server.folder.as_ref()).ok()?;
        let mods = resolved(line);
        let book = lock(&self.startup_review.book);
        let r = book.runs.iter().find(|r| r.key == key)?;
        (r.process == Some((process.0, Some(process.1)))
            && r.inputs.install.as_ref() == Some(&install)
            && r.inputs.mode == mode
            && mode != ApiMode::Unknown
            && r.inputs
                .mods
                .iter()
                .map(|m| (m.id, m.passive, m.dev))
                .eq(mods.iter().map(|m| (m.id, m.passive, m.dev))))
        .then_some(r.id)
    }

    pub(crate) fn review_followed_game(&self, server: &Server, id: u64, game: (u32, u64)) {
        let mut book = lock(&self.startup_review.book);
        if let Some(run) = book
            .runs
            .iter_mut()
            .find(|r| r.id == id && r.key == identity(server) && r.process.is_some())
        {
            run.process = Some((game.0, Some(game.1)));
            drop(book);
            self.startup_review.save();
        }
    }

    pub(crate) fn record_console_answer(&self, server: &Server, id: u64) {
        let mut book = lock(&self.startup_review.book);
        if let Some(run) = book
            .runs
            .iter_mut()
            .find(|r| r.id == id && r.key == identity(server) && r.process.is_some() && r.inputs.rcon.is_some() && !r.console_answered)
        {
            run.console_answered = true;
            drop(book);
            self.startup_review.save();
        }
    }

    pub(crate) fn last_ready_mods(&self, server: &Server) -> Option<Vec<launch::ResolvedMod>> {
        let key = identity(server);
        lock(&self.startup_review.book)
            .runs
            .iter()
            .find(|r| r.key == key && r.normal())
            .map(|r| {
                r.inputs
                    .mods
                    .iter()
                    .map(|m| launch::ResolvedMod {
                        id: m.id,
                        passive: m.passive,
                        dev: m.dev,
                    })
                    .collect()
            })
    }

    pub(crate) fn empty_mod_risk(&self, server: &Server) -> bool {
        self.last_ready_mods(server).is_some_and(|mods| mods.iter().any(|m| !m.passive))
            && resolved(&launch::arguments(server)).iter().all(|m| m.passive)
    }

    pub(crate) fn launch_hold(&self, server: &Server) -> Option<String> {
        server.start_hold().or_else(|| self.mod_start_hold(server))
    }

    pub(crate) fn mod_start_hold(&self, server: &Server) -> Option<String> {
        if server.hold_empty_mods
            && self.startup_review.unavailable.load(std::sync::atomic::Ordering::Acquire)
            && resolved(&launch::arguments(server)).iter().all(|m| m.passive)
        {
            return Some("Startup history is unavailable. Restore the history or the active mod list, or explicitly turn off the empty-list hold in Mods.".into());
        }
        (server.hold_empty_mods && self.empty_mod_risk(server)).then(||
            "The last regular successful start had active mods and this start has none. Restore the list in Mods or review a single stopped start in Server stats.".into())
    }

    #[cfg(test)]
    pub(crate) fn seed_modded_ready_run(&self, server: &Server) {
        let key = identity(server);
        let mut book = lock(&self.startup_review.book);
        let id = book.insert(key, Inputs::proposed(server, "Map -mods=18", ApiMode::Direct));
        book.runs[0].process = Some((1, Some(7)));
        assert!(book.ready(key, id, None));
    }

    /// Optimistic review revision only. Permission is checked separately on the start route.
    /// Include the most recent attempt so even a failed launch invalidates its review.
    pub(crate) fn empty_start_revision(&self, server: &Server) -> Option<String> {
        if !server.hold_empty_mods
            || server.endpoint.is_empty()
            || self.startup_review.unavailable.load(std::sync::atomic::Ordering::Acquire)
        {
            return None;
        }
        let key = identity(server);
        let proposed = resolved(&launch::arguments(server));
        if proposed.iter().any(|m| !m.passive) {
            return None;
        }
        let install = crate::paths::FileId::directory(server.folder.as_ref()).ok()?;
        let book = lock(&self.startup_review.book);
        let latest = book.runs.iter().find(|r| r.key == key)?;
        let ready = book.runs.iter().find(|r| r.key == key && r.normal())?;
        if ready.inputs.install.as_ref() != Some(&install) || !ready.inputs.mods.iter().any(|m| !m.passive) {
            return None;
        }
        let mut revision = DefaultHasher::new();
        (key, latest.id, ready.id, ready.at).hash(&mut revision);
        for m in ready.inputs.mods.iter().chain(&proposed) {
            (m.id, m.passive, m.dev, m.file).hash(&mut revision);
        }
        Some(format!("{:016x}", revision.finish()))
    }

    pub(super) fn check_start_review(&self, server: &Server, approval: Option<&str>) -> Result<(), String> {
        if let Some(why) = server.start_hold() {
            return Err(why);
        }
        let Some(revision) = approval else {
            return self.mod_start_hold(server).map_or(Ok(()), Err);
        };
        if self.empty_start_revision(server).as_deref() != Some(revision) {
            return Err("This installation, launch or mod selection changed. Review it again in Server stats.".into());
        }
        Ok(())
    }

    pub(super) fn begin_start_review(&self, index: usize, server: &Server, respawn: bool, bypass: bool, empty_once: bool) -> Option<u64> {
        if self.config().no_save || server.endpoint.is_empty() {
            return None;
        }
        let mode = if bypass { ApiMode::Bypassed } else { ApiMode::configured(server) };
        let key = identity(server);
        let inputs = Inputs::proposed(server, &launch::arguments(&launch::for_start(server, respawn)), mode);
        let mut book = lock(&self.startup_review.book);
        let changes = book
            .runs
            .iter()
            .find(|r| r.key == key && r.normal() && r.inputs.install == inputs.install)
            .map(|old| mod_changes(&old.inputs.mods, &inputs.mods))
            .unwrap_or_default();
        let id = book.insert(key, inputs);
        book.runs[0].empty_once = empty_once;
        drop(book);
        if !changes.is_empty() {
            let summary = changes.iter().take(5).cloned().collect::<Vec<_>>().join(". ");
            self.note(
                index,
                format!(
                    "{} mod changes since the last successful start. {summary}. Review Server stats, scheduled events and backups.",
                    changes.len()
                ),
            );
        }
        self.startup_review.save();
        Some(id)
    }

    pub(crate) fn record_ready_inputs(&self, server: &Server, id: u64) {
        if self.config().no_save {
            return;
        }
        let key = identity(server);
        let needs_files = lock(&self.startup_review.book)
            .runs
            .iter()
            .any(|r| r.id == id && r.key == key && !r.ready && !r.inputs.mods.is_empty());
        let files = if needs_files { crate::mods::startup_file_ids(server) } else { None };
        let changed = lock(&self.startup_review.book).ready(key, id, files.as_ref());
        if changed {
            self.startup_review.save();
        }
    }

    pub(crate) fn startup_comparison(&self, server: &Server) -> Vec<String> {
        let key = identity(server);
        let mut lines = Vec::new();
        if self.startup_review.unavailable.load(std::sync::atomic::Ordering::Acquire) {
            lines.push("Saved startup history is unavailable. Only observations in memory can be shown.".into());
            if let Some(hold) = self.mod_start_hold(server) {
                lines.push(hold);
            }
        } else if server.hold_empty_mods && self.empty_mod_risk(server) && self.empty_start_revision(server).is_none() {
            lines.push("The installation no longer matches its saved reference. Check the server folder and restore active mods before starting. A single-start approval is unavailable.".into());
        }
        let (latest, previous) = {
            let book = lock(&self.startup_review.book);
            let mut runs = book.runs.iter().filter(|r| r.key == key);
            let latest = runs.next();
            let previous = latest.and_then(|last| runs.find(|r| r.normal() && r.inputs.install == last.inputs.install));
            (latest.cloned(), previous.cloned())
        };
        let Some(latest) = latest else {
            lines.push("Start this map from Hub to collect its first reference.".into());
            return lines;
        };
        let state = if latest.process.is_none() {
            "Launch preparation only"
        } else if !latest.ready {
            "Game readiness unconfirmed"
        } else if latest.empty_once {
            "Game ready after one-time approval, excluded from references"
        } else if latest.normal() {
            "Game ready"
        } else {
            "Bypass ready, excluded from references"
        };
        lines.push(format!("{} · {state}", latest.time()));
        if latest.inputs.rcon.is_none() {
            lines.push("RCON was disabled in the launch settings.".into());
        } else if latest.console_answered {
            lines.push("RCON answered during this run.".into());
        } else if latest.process.is_some() {
            lines.push("No RCON response recorded for this run.".into());
        }
        if let Some(old) = &previous {
            lines.push(format!("Compared with {} · game ready", old.time()));
            let changes = old.inputs.compare(&latest.inputs);
            if changes.is_empty() {
                lines.push("No differences in the comparable launch inputs.".into());
            }
            lines.extend(changes);
            if [old, &latest]
                .iter()
                .any(|r| r.inputs.build.is_none() || r.inputs.mods.iter().any(|m| m.file.is_none()))
            {
                lines.push("Some build or installed mod file IDs are unknown.".into());
            }
        } else {
            lines.push("A comparison needs a previous normal start that reached game readiness.".into());
        }
        if let Some(reference) = if latest.normal() { Some(&latest) } else { previous.as_ref() } {
            let changes = mod_changes(&reference.inputs.mods, &resolved(&launch::arguments(server)));
            if !changes.is_empty() {
                lines.push("Proposed next start · check seasonal mods and make a world backup before removing content.".into());
                lines.extend(changes);
            }
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn empty_active_list_hold_is_opt_in_and_requires_same_map_ready_evidence() {
        let mut server = Server {
            endpoint: "selected".into(),
            ..Default::default()
        };
        let engine = Engine::new(
            Config {
                servers: vec![server.clone()],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        let key = identity(&server);
        assert!(!server.hold_empty_mods);
        assert!(!engine.empty_mod_risk(&server));
        let id = lock(&engine.startup_review.book).insert(key, sample(ApiMode::Direct));
        assert!(!engine.empty_mod_risk(&server));
        {
            let mut book = lock(&engine.startup_review.book);
            book.runs[0].process = Some((12, Some(42)));
            assert!(book.ready(key, id, None));
        }
        assert!(engine.empty_mod_risk(&server));
        assert!(engine.mod_start_hold(&server).is_none());
        let finding = || {
            engine
                .refresh_check_issues()
                .iter()
                .find(|i| i.id.starts_with("empty-mods"))
                .cloned()
                .unwrap()
        };
        assert_eq!(finding().level, crate::checks::Level::Advice);
        assert_eq!(finding().servers, [0]);
        engine.config().servers[0].hold_empty_mods = true;
        assert_eq!(finding().level, crate::checks::Level::Problem);
        server.hold_empty_mods = true;
        assert!(engine.mod_start_hold(&server).is_some());
        server.mods = vec![4];
        assert!(!engine.empty_mod_risk(&server));
        server.passive_mods = vec![4];
        assert!(engine.mod_start_hold(&server).is_some());
        server.map = "AnotherMap_WP".into();
        assert!(engine.mod_start_hold(&server).is_none());
    }

    fn sample(mode: ApiMode) -> Inputs {
        Inputs::proposed(&Server::default(), "Map?ServerPassword=SECRET -mods=1,2-dev -passivemods=2", mode)
    }

    #[test]
    fn single_start_is_bound_to_install_ready_run_attempt_and_exact_passive_list() {
        let root = crate::paths::own_dir("single-start");
        let folder = root.join("installed");
        fs::create_dir_all(&folder).unwrap();
        let mut server = Server {
            folder: folder.to_string_lossy().into_owned(),
            endpoint: "one".into(),
            hold_empty_mods: true,
            ..Default::default()
        };
        let engine = Engine::new(
            Config {
                servers: vec![server.clone()],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        let key = identity(&server);
        engine.seed_modded_ready_run(&server);
        let first = engine.empty_start_revision(&server).unwrap();
        assert!(engine.check_start_review(&server, Some(&first)).is_ok());
        assert!(engine.check_start_review(&server, None).is_err());
        server.mods.push(9);
        server.passive_mods.push(9);
        assert!(engine.check_start_review(&server, Some(&first)).is_err());
        let second = engine.empty_start_revision(&server).unwrap();
        lock(&engine.startup_review.book).insert(key, Inputs::proposed(&server, "Map", ApiMode::Direct));
        assert!(engine.check_start_review(&server, Some(&second)).is_err());
        let third = engine.empty_start_revision(&server).unwrap();
        fs::rename(&folder, root.join("previous")).unwrap();
        fs::create_dir(&folder).unwrap();
        assert!(engine.check_start_review(&server, Some(&third)).is_err());
        assert!(engine.empty_start_revision(&server).is_none());
        assert!(engine
            .startup_comparison(&server)
            .iter()
            .any(|s| s.contains("installation no longer matches")));
        assert!(engine.server(0).unwrap().hold_empty_mods);
    }

    #[test]
    fn approved_ready_starts_never_replace_the_hold_reference_even_after_reopening() {
        let root = crate::paths::own_dir("empty-once-ready");
        let server = Server {
            folder: root.to_string_lossy().into_owned(),
            endpoint: "one".into(),
            hold_empty_mods: true,
            ..Default::default()
        };
        let key = identity(&server);
        let engine = Engine::new(
            Config {
                servers: vec![server.clone()],
                ..Default::default()
            },
            false,
        );
        {
            let mut book = lock(&engine.startup_review.book);
            let id = book.insert(key, Inputs::proposed(&server, "Map -mods=18", ApiMode::Direct));
            book.runs[0].process = Some((1, Some(7)));
            assert!(book.ready(key, id, None));
        }
        for _ in 0..7 {
            let revision = engine.empty_start_revision(&server).unwrap();
            engine.check_start_review(&server, Some(&revision)).unwrap();
            let id = engine.begin_start_review(0, &server, false, false, true).unwrap();
            engine
                .startup_review
                .spawned(id, Inputs::proposed(&server, "Map", ApiMode::Direct), (2, Some(9)));
            assert!(lock(&engine.startup_review.book).ready(key, id, None));
            assert!(engine.check_start_review(&server, None).is_err());
            assert!(engine.check_start_review(&server, Some(&revision)).is_err());
        }
        let path = root.join("review.json");
        let history = History::open(Some(path.clone()));
        *lock(&history.book) = lock(&engine.startup_review.book).clone();
        history.save();
        let reopened = History::open(Some(path));
        *lock(&engine.startup_review.book) = lock(&reopened.book).clone();
        assert!(engine.check_start_review(&server, None).is_err());
        assert_eq!(engine.last_ready_mods(&server).unwrap()[0].id, 18);
        assert!(engine
            .startup_comparison(&server)
            .iter()
            .any(|line| line.contains("one-time approval")));
    }

    #[test]
    fn damaged_history_preserves_the_file_and_blocks_only_opted_in_empty_starts() {
        let root = crate::paths::own_dir("startup-bad-journal");
        let path = root.join("review.json");
        fs::write(&path, b"not a journal").unwrap();
        let bad = History::open(Some(path.clone()));
        let other = History::open(Some(path.clone()));
        assert_ne!(lock(&bad.book).next, lock(&other.book).next);
        bad.save();
        assert_eq!(fs::read(path).unwrap(), b"not a journal");
        let engine = Engine::new(
            Config {
                no_save: true,
                ..Default::default()
            },
            false,
        );
        engine.startup_review.unavailable.store(
            bad.unavailable.load(std::sync::atomic::Ordering::Acquire),
            std::sync::atomic::Ordering::Release,
        );
        let mut server = Server::default();
        assert!(engine.mod_start_hold(&server).is_none());
        server.hold_empty_mods = true;
        assert!(engine.mod_start_hold(&server).unwrap().contains("unavailable"));
        assert!(engine.empty_start_revision(&server).is_none());
        server.mods = vec![18];
        assert!(engine.mod_start_hold(&server).is_none());
    }

    #[test]
    fn adoption_requires_exact_process_and_console_is_not_game_ready() {
        let root = crate::paths::own_dir("startup-reattach");
        fs::create_dir_all(&*root).unwrap();
        let server = Server {
            folder: root.to_string_lossy().into_owned(),
            endpoint: "one".into(),
            ..Default::default()
        };
        let engine = Engine::new(
            Config {
                servers: vec![server.clone()],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        let key = identity(&server);
        let mut inputs = Inputs::proposed(&server, "Map -mods=40", ApiMode::Loader);
        inputs.rcon = Some(31991);
        let id = lock(&engine.startup_review.book).insert(key, inputs.clone());
        engine.startup_review.spawned(id, inputs, (1, Some(88)));
        engine.review_followed_game(&server, id, (2, 99));
        let attach = |pid, time, line| engine.reattach_review(&server, (pid, time), line, ApiMode::Loader);
        assert_eq!(attach(1, 88, "Map -mods=40"), None);
        assert_eq!(attach(2, 100, "Map -mods=40"), None);
        assert_eq!(attach(2, 99, "Map -mods=41"), None);
        assert_eq!(attach(2, 99, "Map -mods=40"), Some(id));
        engine.record_console_answer(&server, id);
        assert!(engine.startup_comparison(&server).iter().any(|s| s.contains("RCON answered")));
        assert!(engine.last_ready_mods(&server).is_none());
    }

    #[test]
    fn failures_and_bypass_cannot_displace_ready_references() {
        let mut book = Book {
            version: 1,
            next: 0,
            runs: VecDeque::new(),
        };
        for _ in 0..2 {
            let id = book.insert(1, sample(ApiMode::Loader));
            assert!(!book.ready(1, id, None));
            book.runs[0].process = Some((42, Some(77)));
            assert!(!book.ready(2, id, None));
            assert!(book.ready(1, id, None));
            assert!(!book.ready(1, id, None));
        }
        for _ in 0..8 {
            book.insert(1, sample(ApiMode::Loader));
        }
        let id = book.insert(1, sample(ApiMode::Bypassed));
        book.runs[0].process = Some((77, Some(10)));
        assert!(!book.ready(1, id - 1, None));
        assert!(book.ready(1, id, None));
        assert_eq!(book.runs.len(), 7);
        assert_eq!(book.runs.iter().filter(|r| r.normal()).count(), 2);
    }

    #[test]
    fn actual_mod_flags_win_and_insertions_do_not_change_relative_order() {
        let old = resolved("-mods=999 -mods=1,2-dev -passivemods=2");
        assert_eq!(old.len(), 2);
        assert!(old[1].dev && old[1].passive);
        assert_eq!(mod_changes(&old, &resolved("-mods=3,1,2-dev -passivemods=2")), ["Added mod 3"]);
        assert!(mod_changes(&old, &resolved("-mods=2,1")).iter().any(|s| s.contains("order")));
        assert!(mod_changes(&old, &[])[0].contains("No active"));
    }

    #[test]
    fn a_replaced_install_cannot_claim_an_old_ready_reference() {
        let root = crate::paths::own_dir("review-install-change");
        let mut book = Book {
            version: 1,
            next: 0,
            runs: VecDeque::new(),
        };
        let mut server = Server::default();
        let first = root.join("map");
        std::fs::create_dir_all(&first).unwrap();
        server.folder = first.to_string_lossy().into_owned();
        let key = identity(&server);
        let inputs = Inputs::proposed(&server, "Map -mods=17", ApiMode::Direct);
        let id = book.insert(key, inputs);
        book.runs[0].process = Some((1, Some(2)));
        assert!(book.ready(key, id, None));
        std::fs::rename(&first, root.join("previous")).unwrap();
        std::fs::create_dir(&first).unwrap();
        let new = Inputs::proposed(&server, "Map -mods=23", ApiMode::Direct);
        book.insert(key, new.clone());
        assert_eq!(book.runs.iter().find(|r| r.normal()).unwrap().id, id);
        let retry = book.insert(key, new);
        book.runs[0].process = Some((3, Some(4)));
        assert!(book.ready(key, retry, None));
        assert!(!book.runs.iter().any(|r| r.id == id));
        assert_eq!(book.runs[0].inputs.mods[0].id, 23);
    }

    #[test]
    fn version_one_references_move_to_stable_profile_keys_once() {
        let root = crate::paths::own_dir("startup-legacy");
        let path = root.join("review.json");
        let server = Server {
            endpoint: "legacy".into(),
            ..Default::default()
        };
        let mut book = Book {
            version: 1,
            next: 0,
            runs: VecDeque::new(),
        };
        let key = legacy_identity(&server);
        let id = book.insert(key, sample(ApiMode::Direct));
        book.runs[0].process = Some((1, Some(2)));
        assert!(book.ready(key, id, None));
        fs::write(&path, serde_json::to_vec(&book).unwrap()).unwrap();
        let loaded = History::open_for_servers(Some(path.clone()), std::slice::from_ref(&server));
        loaded.save();
        let reopened = History::open(Some(path));
        let migrated = lock(&reopened.book);
        assert_eq!(migrated.version, 2);
        assert_eq!(migrated.runs[0].key, identity(&server));
        assert!(migrated.runs[0].normal());
    }

    #[test]
    fn ready_evidence_survives_reopening_without_command_lines() {
        let root = crate::paths::TestDir::new("startup-evidence");
        let path = root.join("startup-review.json");
        let history = History::open(Some(path.clone()));
        let id = lock(&history.book).insert(12, sample(ApiMode::Direct));
        history.spawned(id, sample(ApiMode::Direct), (17, Some(48)));
        assert!(lock(&history.book).ready(12, id, Some(&[(1, 90)].into_iter().collect())));
        history.save();
        assert!(!fs::read_to_string(&path).unwrap().contains("SECRET"));
        let loaded = History::open(Some(path));
        let book = lock(&loaded.book);
        assert!(book.runs[0].normal());
        assert_eq!(book.runs[0].inputs.mods[0].file, Some(90));
    }

    #[test]
    fn map_install_and_profile_separate_the_reference_but_mods_do_not() {
        let mut server = Server::default();
        let key = identity(&server);
        server.mods.push(9);
        assert_eq!(identity(&server), key);
        for field in ["map", "folder", "endpoint"] {
            let mut other = server.clone();
            match field {
                "map" => other.map.push('x'),
                "folder" => other.folder.push('x'),
                _ => other.endpoint.push('x'),
            }
            assert_ne!(identity(&other), key);
        }
    }
}
