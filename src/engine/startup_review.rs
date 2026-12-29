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

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ModFinding {
    pub code: &'static str,
    pub severity: &'static str,
    pub message: String,
}

impl ModFinding {
    pub(crate) fn new(code: &'static str, severity: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            severity,
            message: message.into(),
        }
    }
}

fn mod_changes(old: &[Mod], new: &[Mod]) -> Vec<String> {
    mod_findings(old, new).into_iter().map(|finding| finding.message).collect()
}

fn mod_findings(old: &[Mod], new: &[Mod]) -> Vec<ModFinding> {
    let by_id = |items: &[Mod]| {
        items
            .iter()
            .enumerate()
            .map(|(i, m)| (m.id, i))
            .collect::<std::collections::HashMap<_, _>>()
    };
    let (a, b) = (by_id(old), by_id(new));
    let mut changes = Vec::new();
    let mut add = |code, severity, text: String| changes.push(ModFinding::new(code, severity, text));
    if old.iter().any(|m| !m.passive) && new.iter().all(|m| m.passive) {
        add("empty", "warning", "No active mods remain".to_owned());
    }
    for m in old {
        let Some(&i) = b.get(&m.id) else {
            add("removed", "warning", format!("Removed mod {}", m.id));
            continue;
        };
        let n = &new[i];
        if n.passive != m.passive {
            add(
                if n.passive { "passive" } else { "active" },
                "warning",
                format!("Mod {} is now {}", m.id, if n.passive { "passive" } else { "active" }),
            );
        }
        if n.dev != m.dev {
            add(
                "build",
                "warning",
                format!(
                    "Mod {} changed to the {} version",
                    m.id,
                    if n.dev { "development" } else { "release" }
                ),
            );
        }
        if let (Some(before), Some(after)) = (m.file, n.file) {
            if before != after {
                add("file", "warning", format!("Mod {} file {before} → {after}", m.id));
            }
        }
    }
    for m in new.iter().filter(|m| !a.contains_key(&m.id)) {
        add("added", "note", format!("Added mod {}", m.id));
    }
    if old
        .iter()
        .map(|m| m.id)
        .filter(|id| b.contains_key(id))
        .ne(new.iter().map(|m| m.id).filter(|id| a.contains_key(id)))
    {
        add("order", "warning", "Relative order of retained mods changed".into());
    }
    changes
}

#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
fn expired_event_name(server: &Server, mod_id: u64) -> Option<&str> {
    if !server.schedule_events {
        return None;
    }
    let today = Local::now().date_naive();
    let active: HashSet<u64> = crate::events::running(server, today)
        .into_iter()
        .filter_map(|event| event.mod_id())
        .collect();
    if active.contains(&mod_id) {
        return None;
    }
    server
        .events
        .iter()
        .find(|event| event.scheduled && event.mod_id() == Some(mod_id))
        .map(|event| event.name.as_str())
}

type PluginVersions = std::collections::BTreeMap<String, (bool, String)>;
type PluginLoads = std::collections::BTreeMap<String, ObservedLoad>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum ObservedLoad {
    Loaded,
    Failed,
    DependencyMissing,
}

#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
fn observed_from_reports(
    reports: &std::collections::BTreeMap<String, &'static str>,
    crash_markers: &std::collections::HashSet<String>,
) -> PluginLoads {
    reports
        .iter()
        .filter_map(|(name, &status)| {
            let state = match status {
                "Loaded" if !crash_markers.contains(name) => ObservedLoad::Loaded,
                "Failed" => ObservedLoad::Failed,
                "Dependency missing" => ObservedLoad::DependencyMissing,
                _ => return None,
            };
            Some((name.clone(), state))
        })
        .collect()
}

fn compare_plugins(before: &PluginVersions, after: &PluginVersions) -> Vec<String> {
    let mut lines = Vec::new();
    for (name, old) in before {
        let Some(new) = after.get(name) else {
            lines.push(format!("{name} left the managed plugin list"));
            continue;
        };
        if old.0 != new.0 {
            lines.push(format!("Plugin {name} {}", if new.0 { "enabled" } else { "disabled" }));
        }
        if !old.1.is_empty() && !new.1.is_empty() && old.1 != new.1 {
            lines.push(format!("Plugin {name} {} → {}", old.1, new.1));
        }
    }
    for name in after.keys().filter(|name| !before.contains_key(*name)) {
        lines.push(format!("New managed plugin {name}"));
    }
    lines
}

fn format_plugin_names(names: &[&str]) -> String {
    const MAX_SHOWN: usize = 6;
    if names.len() <= MAX_SHOWN {
        names.join(", ")
    } else {
        format!("{}, +{} more", names[..MAX_SHOWN].join(", "), names.len() - MAX_SHOWN)
    }
}

#[derive(Default)]
struct DiffCategories {
    game: bool,
    mods: bool,
    plugins: bool,
    settings: bool,
}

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

    fn compare(&self, other: &Self) -> (Vec<String>, DiffCategories) {
        let mut categories = DiffCategories::default();
        let mut lines = mod_changes(&self.mods, &other.mods);
        categories.mods = !lines.is_empty();
        if self.mode != other.mode {
            categories.plugins = true;
            lines.push(format!("ArkAPI mode {:?} → {:?}", self.mode, other.mode));
        }
        if let (Some(a), Some(b)) = (&self.api_version, &other.api_version) {
            if a != b {
                categories.plugins = true;
                lines.push(format!("Configured ArkAPI version {a} → {b}"));
            }
        }
        if let (Some(a), Some(b)) = (&self.plugins, &other.plugins) {
            let plugin_lines = compare_plugins(a, b);
            categories.plugins |= !plugin_lines.is_empty();
            lines.extend(plugin_lines);
        }
        if let (Some(a), Some(b)) = (self.depot, other.depot) {
            if a != b {
                categories.game = true;
                lines.push(format!("Depot manifest {a} → {b}"));
            }
        }
        if self.game_port != other.game_port {
            categories.settings = true;
            lines.push(format!("Game port {} → {}", self.game_port, other.game_port));
        }
        if self.rcon != other.rcon {
            categories.settings = true;
            let rcon = |port: Option<u16>| port.map_or_else(|| "off".to_owned(), |p| p.to_string());
            lines.push(format!("RCON {} → {}", rcon(self.rcon), rcon(other.rcon)));
        }
        if self.max_players != other.max_players {
            categories.settings = true;
            lines.push(format!("Profile player limit {} → {}", self.max_players, other.max_players));
        }
        if let (Some(a), Some(b)) = (self.build, other.build) {
            if a != b {
                categories.game = true;
                lines.push(format!("Game build {a} → {b}"));
            }
        }
        for (i, key) in RATES.iter().enumerate() {
            if self.rates[i] != other.rates[i] {
                categories.settings = true;
                let show = |n: Option<f64>| n.map_or_else(|| "unknown or unset".into(), |n| n.to_string());
                lines.push(format!("{key} {} → {}", show(self.rates[i]), show(other.rates[i])));
            }
        }
        (lines, categories)
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Attempt {
    key: u64,
    id: u64,
    at: i64,
    process: Option<(u32, Option<u64>)>,
    #[serde(default)]
    loader_started: Option<std::time::SystemTime>,
    #[serde(default)]
    console_answered: bool,
    #[serde(default)]
    empty_once: bool,
    ready: bool,
    #[serde(default)]
    plugin_loads: Option<PluginLoads>,
    inputs: Inputs,
}
impl Attempt {
    fn normal(&self) -> bool {
        self.ready && !self.empty_once && self.process.is_some() && matches!(self.inputs.mode, ApiMode::Direct | ApiMode::Loader)
    }
    fn verified_plugins(&self) -> bool {
        if !self.normal() || self.inputs.mode != ApiMode::Loader {
            return false;
        }
        let (Some(managed), Some(loads)) = (&self.inputs.plugins, &self.plugin_loads) else {
            return false;
        };
        let mut enabled = 0usize;
        for (name, (on, version)) in managed {
            if *on {
                enabled += 1;
                if version.is_empty() || loads.get(name) != Some(&ObservedLoad::Loaded) {
                    return false;
                }
            }
        }
        enabled > 0 && loads.values().all(|state| *state == ObservedLoad::Loaded)
    }
    fn has_plugin_load_problem(&self) -> bool {
        self.plugin_loads
            .as_ref()
            .is_some_and(|loads| loads.values().any(|state| *state != ObservedLoad::Loaded))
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
            loader_started: None,
            console_answered: false,
            empty_once: false,
            ready: false,
            plugin_loads: None,
            inputs,
        });
        self.trim(key);
        self.next
    }

    fn trim(&mut self, key: u64) {
        let (mut total, mut successes, mut verified_plugins) = (0, 0, 0);
        self.runs.retain(|r| {
            if r.key != key {
                return true;
            }
            total += 1;
            if r.normal() {
                successes += 1;
            }
            if r.verified_plugins() {
                verified_plugins += 1;
            }
            total <= 5 || (r.normal() && successes <= 2) || (r.verified_plugins() && verified_plugins <= 1)
        });
        self.runs.truncate(1024);
    }

    #[cfg(test)]
    fn ready(&mut self, key: u64, id: u64, files: Option<&std::collections::HashMap<u64, u64>>) -> bool {
        self.ready_with_plugins(key, id, files, None)
    }

    fn ready_with_plugins(
        &mut self,
        key: u64,
        id: u64,
        files: Option<&std::collections::HashMap<u64, u64>>,
        plugin_loads: Option<PluginLoads>,
    ) -> bool {
        let Some(r) = self.runs.iter_mut().find(|r| r.key == key) else {
            return false;
        };
        if r.id != id || r.ready || r.process.is_none() {
            return false;
        }
        for m in &mut r.inputs.mods {
            m.file = files.and_then(|f| f.get(&m.id)).copied().filter(|id| *id != 0);
        }
        if r.inputs.mode == ApiMode::Loader && r.inputs.plugins.is_some() {
            if let Some(loads) = plugin_loads.filter(|m| !m.is_empty()) {
                r.plugin_loads = Some(loads);
            }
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
    consumed_reviews: Mutex<VecDeque<(u64, String)>>,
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
            consumed_reviews: Mutex::new(VecDeque::new()),
        }
    }

    fn review_consumed(&self, key: u64, revision: &str) -> bool {
        lock(&self.consumed_reviews)
            .iter()
            .any(|(saved_key, saved_revision)| *saved_key == key && saved_revision == revision)
    }

    fn consume_review(&self, key: u64, revision: &str) {
        let mut consumed = lock(&self.consumed_reviews);
        if consumed
            .iter()
            .any(|(saved_key, saved_revision)| *saved_key == key && saved_revision == revision)
        {
            return;
        }
        consumed.push_front((key, revision.to_owned()));
        consumed.truncate(64);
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

    #[cfg(test)]
    pub(super) fn spawned(&self, id: u64, inputs: Inputs, process: (u32, Option<u64>)) {
        self.spawned_at(id, inputs, process, std::time::SystemTime::now());
    }

    pub(super) fn spawned_at(&self, id: u64, inputs: Inputs, process: (u32, Option<u64>), started: std::time::SystemTime) {
        let mut book = lock(&self.book);
        let Some(r) = book.runs.iter_mut().find(|r| r.id == id && r.process.is_none()) else {
            return;
        };
        r.loader_started = (inputs.mode == ApiMode::Loader).then_some(started);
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

    /// Only used after exact process, installation and launch arguments were matched.
    #[cfg(feature = "desktop")]
    pub(crate) fn reattached_loader_start(&self, id: u64) -> Option<std::time::SystemTime> {
        lock(&self.startup_review.book)
            .runs
            .iter()
            .find(|r| r.id == id && r.inputs.mode == ApiMode::Loader)?
            .loader_started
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

    /// Compare against the same game-ready run used for the launch log. Never infer a file change from a missing ID.
    pub(crate) fn proposed_mod_findings(
        &self,
        server: &Server,
        next: &[launch::ResolvedMod],
        files: Option<&std::collections::HashMap<u64, u64>>,
    ) -> Vec<ModFinding> {
        let key = identity(server);
        let old = lock(&self.startup_review.book)
            .runs
            .iter()
            .find(|r| r.key == key && r.normal())
            .map(|r| r.inputs.mods.clone());
        let Some(old) = old else { return Vec::new() };
        let proposed: Vec<_> = next
            .iter()
            .map(|m| Mod {
                id: m.id,
                passive: m.passive,
                dev: m.dev,
                file: files.and_then(|f| f.get(&m.id).copied()).filter(|id| *id != 0),
            })
            .collect();
        mod_findings(&old, &proposed)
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
            "The last regular successful start had active mods and this start has none. Restore the list in Mods or, while stopped, review a single start from Start or Server stats.".into())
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
        if self.startup_review.review_consumed(identity(server), revision) {
            return Err("This single-start approval was already used. Review it again before starting.".into());
        }
        if self.empty_start_revision(server).as_deref() != Some(revision) {
            return Err("This installation, launch or mod selection changed. Review it again in Server stats.".into());
        }
        Ok(())
    }

    /// Actionable mod findings for a local desktop launch review.
    /// Empty for routine safe starts (no baseline, unchanged mods, or purely added mods).
    #[cfg_attr(not(feature = "desktop"), allow(dead_code))]
    pub(crate) fn mod_launch_warnings(&self, server: &Server) -> Vec<ModFinding> {
        let next = launch::resolved_mods(&launch::arguments(server));
        if self.startup_review.unavailable.load(std::sync::atomic::Ordering::Acquire) {
            return self
                .mod_start_hold(server)
                .map(|hold| vec![ModFinding::new("hold", "problem", hold)])
                .unwrap_or_default();
        }
        let key = identity(server);
        let has_file_ids = lock(&self.startup_review.book)
            .runs
            .iter()
            .find(|r| r.key == key && r.normal())
            .map(|r| r.inputs.mods.iter().any(|m| m.file.is_some()));
        let Some(has_file_ids) = has_file_ids else {
            return Vec::new();
        };
        let files = has_file_ids.then(|| crate::mods::startup_file_ids(server)).flatten();
        let mut findings = self.proposed_mod_findings(server, &next, files.as_ref());
        findings.retain(|finding| finding.severity != "note");
        if findings.is_empty() {
            return findings;
        }
        for finding in &mut findings {
            if finding.code == "empty" {
                if server.hold_empty_mods {
                    finding.severity = "problem";
                    finding.message = if self.empty_start_revision(server).is_some() {
                        "All active mods disappeared since the last successful start. This server's empty-list hold blocks automatic and unreviewed starts.".into()
                    } else {
                        "All active mods disappeared and this installation no longer matches its saved reference. Restore active mods or verify the server folder before starting; single-start approval is unavailable.".into()
                    };
                } else {
                    finding.message = "All active mods disappeared since the last successful start. Warning mode lets automatic starts continue; enable the empty-list hold in Mods to block them.".into();
                }
            } else if finding.code == "removed" {
                if let Some(id) = finding.message.strip_prefix("Removed mod ").and_then(|s| s.parse::<u64>().ok()) {
                    if let Some(event) = expired_event_name(server, id) {
                        finding.message = format!("Removed mod {id} (scheduled event {event} is not active today)");
                    }
                }
            }
        }
        findings
    }

    /// Optimistic review revision for one unchanged local launch after reviewing mod warnings.
    /// Bound to installation, profile, baseline ready run, latest attempt, hold mode and exact resolved mods.
    #[cfg_attr(not(feature = "desktop"), allow(dead_code))]
    pub(crate) fn mod_review_revision(&self, server: &Server) -> Option<String> {
        if server.endpoint.is_empty()
            || server.start_hold().is_some()
            || self.startup_review.unavailable.load(std::sync::atomic::Ordering::Acquire)
        {
            return None;
        }
        let key = identity(server);
        let next = launch::resolved_mods(&launch::arguments(server));
        let install = crate::paths::FileId::directory(server.folder.as_ref()).ok();
        let (latest_id, ready_id, ready_at, ready_install, ready_mods) = {
            let book = lock(&self.startup_review.book);
            let latest = book.runs.iter().find(|r| r.key == key)?;
            let ready = book.runs.iter().find(|r| r.key == key && r.normal())?;
            (
                latest.id,
                ready.id,
                ready.at,
                ready.inputs.install.clone(),
                ready.inputs.mods.clone(),
            )
        };
        let empty_risk = ready_mods.iter().any(|m| !m.passive) && next.iter().all(|m| m.passive);
        if server.hold_empty_mods && empty_risk && (install.is_none() || ready_install != install) {
            return None;
        }
        let files = ready_mods
            .iter()
            .any(|m| m.file.is_some())
            .then(|| crate::mods::startup_file_ids(server))
            .flatten();
        let proposed: Vec<Mod> = next
            .iter()
            .map(|m| Mod {
                id: m.id,
                passive: m.passive,
                dev: m.dev,
                file: files.as_ref().and_then(|f| f.get(&m.id).copied()).filter(|id| *id != 0),
            })
            .collect();
        let install_bytes = serde_json::to_vec(&install).ok();
        let mut revision = DefaultHasher::new();
        "mod-review-v1".hash(&mut revision);
        (
            key,
            latest_id,
            ready_id,
            ready_at,
            server.hold_empty_mods,
            server.clean_mods_on_start,
            install_bytes,
        )
            .hash(&mut revision);
        for m in ready_mods.iter().chain(&proposed) {
            (m.id, m.passive, m.dev, m.file).hash(&mut revision);
        }
        Some(format!("{:016x}", revision.finish()))
    }

    #[cfg_attr(not(feature = "desktop"), allow(dead_code))]
    pub(crate) fn check_mod_review(&self, server: &Server, revision: &str) -> Result<(), String> {
        if let Some(why) = server.start_hold() {
            return Err(why);
        }
        let key = identity(server);
        if self.startup_review.review_consumed(key, revision) {
            return Err("This mod review approval was already used. Review the server again before starting.".into());
        }
        if self.mod_review_revision(server).as_deref() != Some(revision) {
            return Err("This installation, launch or mod selection changed. Review the mod warnings again before starting.".into());
        }
        Ok(())
    }

    pub(super) fn consume_start_review(&self, server: &Server, revision: &str) {
        self.startup_review.consume_review(identity(server), revision);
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
        let (needs_files, needs_plugins) = {
            let book = lock(&self.startup_review.book);
            book.runs
                .iter()
                .find(|r| r.id == id && r.key == key && !r.ready)
                .map_or((false, false), |r| {
                    (
                        !r.inputs.mods.is_empty(),
                        r.inputs.mode == ApiMode::Loader && r.inputs.plugins.is_some(),
                    )
                })
        };
        let files = if needs_files { crate::mods::startup_file_ids(server) } else { None };
        let plugin_loads = if needs_plugins {
            self.capture_ready_plugin_loads(server, id)
        } else {
            None
        };
        let changed = lock(&self.startup_review.book).ready_with_plugins(key, id, files.as_ref(), plugin_loads);
        if changed {
            self.startup_review.save();
        }
    }

    #[cfg(feature = "desktop")]
    fn capture_ready_plugin_loads(&self, server: &Server, id: u64) -> Option<PluginLoads> {
        let loader_run = {
            let live = self.live();
            live.iter()
                .find(|entry| entry.review_attempt == Some(id) && entry.api_mode == ApiMode::Loader && !entry.on_loader && entry.game_seen)
                .and_then(|entry| entry.plugin_launch.zip(entry.process.as_ref().map(|p| p.pid())))
        };
        let (since, pid) = loader_run?;
        let inventory = crate::plugins::inventory(&server.win64()).ok()?;
        let reports = crate::engine::plugin_reports(server, pid, since, &inventory.plugins);
        if reports.is_empty() {
            return None;
        }
        let crash_markers: HashSet<String> = inventory
            .plugins
            .iter()
            .filter(|p| p.crash_marker)
            .map(|p| p.name.clone())
            .collect();
        let loads = observed_from_reports(&reports, &crash_markers);
        (!loads.is_empty()).then_some(loads)
    }

    #[cfg(not(feature = "desktop"))]
    fn capture_ready_plugin_loads(&self, _server: &Server, _id: u64) -> Option<PluginLoads> {
        None
    }

    #[cfg_attr(not(feature = "desktop"), allow(dead_code))]
    pub(crate) fn record_plugin_load_reports(
        &self,
        server: &Server,
        index: usize,
        generation: u64,
        pid: u32,
        reports: &std::collections::BTreeMap<String, &'static str>,
        crash_markers: &HashSet<String>,
    ) {
        if self.config().no_save || server.endpoint.is_empty() || reports.is_empty() {
            return;
        }
        let attempt = {
            let live = self.live();
            live.get(index)
                .filter(|entry| {
                    entry.run_generation == generation
                        && entry.api_mode == ApiMode::Loader
                        && !entry.on_loader
                        && entry.game_seen
                        && entry.process.as_ref().is_some_and(|p| p.pid() == pid)
                })
                .and_then(|entry| entry.review_attempt)
        };
        let Some(id) = attempt else { return };
        let loads = observed_from_reports(reports, crash_markers);
        self.record_observed_plugin_loads(server, id, pid, loads);
    }

    #[cfg_attr(not(feature = "desktop"), allow(dead_code))]
    fn record_observed_plugin_loads(&self, server: &Server, id: u64, pid: u32, loads: PluginLoads) -> bool {
        if loads.is_empty() {
            return false;
        }
        let key = identity(server);
        let mut book = lock(&self.startup_review.book);
        let Some(run) = book.runs.iter_mut().find(|r| {
            r.id == id
                && r.key == key
                && r.process.is_some_and(|(p, _)| p == pid)
                && r.inputs.mode == ApiMode::Loader
                && r.inputs.plugins.is_some()
        }) else {
            return false;
        };
        if run.plugin_loads.as_ref() == Some(&loads) {
            return false;
        }
        run.plugin_loads = Some(loads);
        book.trim(key);
        drop(book);
        self.startup_review.save();
        true
    }

    #[cfg(feature = "desktop")]
    pub(super) fn maintenance_loads_verified(&self, id: u64) -> bool {
        lock(&self.startup_review.book).runs.iter().any(|r| {
            r.id == id
                && (r.verified_plugins()
                    || r.normal()
                        && r.inputs.mode == ApiMode::Loader
                        && r.inputs.plugins.as_ref().is_some_and(|plugins| plugins.values().all(|(on, _)| !on))
                        && r.plugin_loads
                            .as_ref()
                            .is_none_or(|loads| loads.values().all(|state| *state == ObservedLoad::Loaded)))
        })
    }

    #[cfg_attr(not(feature = "desktop"), allow(dead_code))]
    pub(crate) fn last_verified_plugins(&self, server: &Server) -> std::collections::BTreeMap<String, (String, String)> {
        let Ok(install) = crate::paths::FileId::directory(server.folder.as_ref()) else {
            return Default::default();
        };
        let mut verified = std::collections::BTreeMap::new();
        let book = lock(&self.startup_review.book);
        for run in book
            .runs
            .iter()
            .filter(|r| r.inputs.install.as_ref() == Some(&install) && r.normal() && r.inputs.mode == ApiMode::Loader)
        {
            let (Some(managed), Some(loads)) = (&run.inputs.plugins, &run.plugin_loads) else {
                continue;
            };
            for (name, (enabled, version)) in managed {
                if !*enabled || version.is_empty() || verified.contains_key(name) {
                    continue;
                }
                if loads.get(name) == Some(&ObservedLoad::Loaded) {
                    verified.insert(name.clone(), (version.clone(), run.time()));
                }
            }
        }
        verified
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
        let (latest, previous, verified_plugins, incomplete_since_ready) = {
            let book = lock(&self.startup_review.book);
            let runs: Vec<&Attempt> = book.runs.iter().filter(|r| r.key == key).collect();
            let latest = runs.first().copied();
            let previous = latest.and_then(|last| {
                runs.iter()
                    .skip(1)
                    .copied()
                    .find(|r| r.normal() && r.inputs.install == last.inputs.install)
            });
            let verified_plugins = latest.and_then(|last| {
                runs.iter()
                    .copied()
                    .find(|r| r.verified_plugins() && r.inputs.install == last.inputs.install)
            });
            let incomplete_since_ready: Vec<String> = latest
                .map(|_| {
                    runs.iter()
                        .skip(1)
                        .copied()
                        .take_while(|r| !r.normal())
                        .filter(|r| r.process.is_none())
                        .map(Attempt::time)
                        .collect()
                })
                .unwrap_or_default();
            (
                latest.cloned(),
                previous.cloned(),
                verified_plugins.cloned(),
                incomplete_since_ready,
            )
        };
        let Some(latest) = latest else {
            lines.push("Start this map from Hub to collect its first reference.".into());
            return lines;
        };
        let state = if latest.process.is_none() {
            "Incomplete pre-launch attempt (game process did not start)"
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
        if !incomplete_since_ready.is_empty() {
            let count = incomplete_since_ready.len();
            let noun = if count == 1 { "attempt" } else { "attempts" };
            lines.push(format!(
                "Earlier incomplete pre-launch {noun} since the last game-ready start: {count} (most recent {}).",
                incomplete_since_ready[0]
            ));
        }
        if latest.inputs.rcon.is_none() {
            lines.push("RCON disabled in the launch settings.".into());
        } else if latest.console_answered {
            lines.push("RCON answered during this run.".into());
        } else if latest.process.is_some() {
            lines.push("RCON unavailable or unanswered during this run.".into());
        } else {
            lines.push("RCON not tested because launch stopped before starting the game.".into());
        }
        let mut categories = DiffCategories::default();
        match latest.inputs.mode {
            ApiMode::Bypassed => {
                lines.push("ArkAPI bypassed for this run; plugins were not loaded.".into());
            }
            ApiMode::Direct => {
                lines.push("Direct start without ArkAPI; plugins are inactive.".into());
            }
            ApiMode::Loader | ApiMode::Unknown => {
                if let Some(managed) = &latest.inputs.plugins {
                    let enabled: Vec<&str> = managed.iter().filter_map(|(name, (on, _))| on.then_some(name.as_str())).collect();
                    let disabled = managed.len() - enabled.len();
                    lines.push(format!(
                        "Managed plugins at launch: {} enabled, {disabled} disabled.",
                        enabled.len()
                    ));
                    if latest.process.is_none() {
                        lines.push("Observed plugin loads: none (launch stopped before ArkAPI started).".into());
                    } else if let Some(loads) = &latest.plugin_loads {
                        let mut loaded = 0usize;
                        let mut failed = Vec::new();
                        let mut missing_dep = Vec::new();
                        let mut unknown = Vec::new();
                        for &name in &enabled {
                            match loads.get(name) {
                                Some(ObservedLoad::Loaded) => loaded += 1,
                                Some(ObservedLoad::Failed) => failed.push(name),
                                Some(ObservedLoad::DependencyMissing) => missing_dep.push(name),
                                None => unknown.push(name),
                            }
                        }
                        for (name, status) in loads {
                            if !enabled.contains(&name.as_str()) {
                                match status {
                                    ObservedLoad::Failed => failed.push(name.as_str()),
                                    ObservedLoad::DependencyMissing => missing_dep.push(name.as_str()),
                                    ObservedLoad::Loaded => {}
                                }
                            }
                        }
                        if !failed.is_empty() || !missing_dep.is_empty() {
                            categories.plugins = true;
                        }
                        if !enabled.is_empty()
                            && loaded == enabled.len()
                            && failed.is_empty()
                            && missing_dep.is_empty()
                            && unknown.is_empty()
                        {
                            lines.push(format!(
                                "Observed plugin loads: all {loaded} enabled managed plugins verified loaded."
                            ));
                        } else {
                            let mut parts = vec![format!("{loaded} loaded")];
                            if !failed.is_empty() {
                                parts.push(format!("{} failed ({})", failed.len(), format_plugin_names(&failed)));
                            }
                            if !missing_dep.is_empty() {
                                parts.push(format!(
                                    "{} missing dependency ({})",
                                    missing_dep.len(),
                                    format_plugin_names(&missing_dep)
                                ));
                            }
                            if !unknown.is_empty() {
                                parts.push(format!("{} unknown ({})", unknown.len(), format_plugin_names(&unknown)));
                            }
                            lines.push(format!("Observed plugin loads: {}.", parts.join(", ")));
                        }
                    } else {
                        lines.push("Observed plugin loads: unknown (no complete, attributable ArkAPI startup log recorded).".into());
                    }
                } else {
                    lines.push("Managed plugin versions and observed load results: unknown (not captured for this attempt).".into());
                }
            }
        }
        let last_game_ready = if latest.normal() { Some(&latest) } else { previous.as_ref() };
        if let Some(vp) = &verified_plugins {
            if last_game_ready.map(|r| r.id) != Some(vp.id) {
                categories.plugins = true;
                lines.push(format!(
                    "Last verified plugin state: {} (retained separately from the last game-ready launch).",
                    vp.time()
                ));
                if let (Some(before), Some(after)) = (&vp.inputs.plugins, &latest.inputs.plugins) {
                    let plugin_diffs = compare_plugins(before, after);
                    if !plugin_diffs.is_empty() {
                        lines.push("Plugin changes since last verified plugin state:".into());
                        lines.extend(plugin_diffs);
                    }
                }
            } else {
                lines.push(format!("Last verified plugin state matches {} · game ready.", vp.time()));
            }
        } else if latest.inputs.mode == ApiMode::Loader
            && latest
                .inputs
                .plugins
                .as_ref()
                .is_some_and(|managed| managed.values().any(|(on, _)| *on))
        {
            lines.push("Last verified plugin state: unknown (no verified ArkAPI load pass recorded for this installation).".into());
        }
        if let Some(old) = &previous {
            lines.push(format!("Compared with {} · game ready", old.time()));
            let (changes, diff_categories) = old.inputs.compare(&latest.inputs);
            categories.game |= diff_categories.game;
            categories.mods |= diff_categories.mods;
            categories.plugins |= diff_categories.plugins;
            categories.settings |= diff_categories.settings;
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
        if let Some(reference) = last_game_ready {
            let changes = mod_changes(&reference.inputs.mods, &resolved(&launch::arguments(server)));
            if !changes.is_empty() {
                categories.mods = true;
                lines.push("Proposed next start · check seasonal mods and make a world backup before removing content.".into());
                lines.extend(changes);
            }
        }
        if categories.game {
            lines.push("Review next: open More, Roll back version for an older game build and Console for startup logs.".into());
        }
        if categories.mods {
            lines.push("Review next: open Mods to inspect load order, Console for logs, and Backups before restoring.".into());
        }
        if categories.plugins || latest.has_plugin_load_problem() {
            lines.push("Review next: open Server plugins to undo or go back a version, and Console/ArkAPI logs.".into());
        }
        if categories.settings {
            lines.push("Review next: open Game settings editor and Launch options.".into());
        }
        if latest.process.is_none() && !categories.game && !categories.mods && !categories.plugins && !categories.settings {
            lines.push("Review next: open Console for pre-launch logs, Launch options, Game settings, or Backups.".into());
        }
        lines.truncate(512);
        for line in &mut lines {
            if line.chars().any(char::is_control) {
                *line = line.chars().filter(|ch| !ch.is_control()).collect();
            }
            if line.len() > 1024 {
                let mut end = 1024;
                while end > 0 && !line.is_char_boundary(end) {
                    end -= 1;
                }
                line.truncate(end);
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
        let changes = mod_findings(&old, &resolved("-mods=2,1,3"));
        let labels: Vec<_> = changes.iter().map(|finding| (finding.code, finding.severity)).collect();
        assert_eq!(
            labels,
            [("active", "warning"), ("build", "warning"), ("added", "note"), ("order", "warning")]
        );
        assert_eq!(mod_findings(&old, &[])[0].code, "empty");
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

    #[cfg(feature = "desktop")]
    #[test]
    fn reg_1222_a5_no_tracked_plugin_on() {
        let server = Server::default();
        let engine = Engine::new(
            Config {
                no_save: true,
                ..Default::default()
            },
            false,
        );
        let key = identity(&server);
        let run = |on, observed: Option<ObservedLoad>| {
            let mut inputs = Inputs::proposed(&server, "Map", ApiMode::Loader);
            inputs.plugins = Some(PluginVersions::from([("Shop".into(), (on, "1".into()))]));
            let id = lock(&engine.startup_review.book).insert(key, inputs.clone());
            engine.startup_review.spawned(id, inputs, (100, Some(1000)));
            assert!(!engine.maintenance_loads_verified(id));
            let loads = observed.map(|status| PluginLoads::from([("Other".into(), status)]));
            assert!(lock(&engine.startup_review.book).ready_with_plugins(key, id, None, loads));
            assert!(!lock(&engine.startup_review.book)
                .runs
                .iter()
                .any(|r| r.id == id && r.verified_plugins()));
            engine.maintenance_loads_verified(id)
        };
        assert!(!run(true, None));
        assert!(!run(false, Some(ObservedLoad::Failed)));
        assert!(run(false, None));
        assert!(run(false, Some(ObservedLoad::Loaded)));
    }

    #[test]
    fn verified_plugin_state_is_retained_separately_from_game_ready_and_survives_failures() {
        let root = crate::paths::own_dir("startup-verified-plugins");
        fs::create_dir_all(&*root).unwrap();
        let server = Server {
            folder: root.to_string_lossy().into_owned(),
            endpoint: "cluster-a".into(),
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

        // Run 1: Normal game-ready Loader run with all enabled managed plugins observed loaded.
        let mut plugins_v1 = PluginVersions::new();
        plugins_v1.insert("Permissions".into(), (true, "1.2".into()));
        plugins_v1.insert("ArkShop".into(), (true, "1.81".into()));
        plugins_v1.insert("DisabledTool".into(), (false, "1.0".into()));
        let mut inputs_v1 = Inputs::proposed(&server, "Map -mods=18", ApiMode::Loader);
        inputs_v1.plugins = Some(plugins_v1);
        inputs_v1.rcon = Some(27020);
        let run1 = lock(&engine.startup_review.book).insert(key, inputs_v1.clone());
        engine.startup_review.spawned(run1, inputs_v1, (100, Some(1000)));
        let mut loads_v1 = PluginLoads::new();
        loads_v1.insert("Permissions".into(), ObservedLoad::Loaded);
        loads_v1.insert("ArkShop".into(), ObservedLoad::Loaded);
        assert!(lock(&engine.startup_review.book).ready_with_plugins(key, run1, None, Some(loads_v1)));

        // Run 2..8: Multiple game-ready runs where ArkShop 1.82 fails to load; trim must keep Run 1.
        let mut plugins_v2 = PluginVersions::new();
        plugins_v2.insert("Permissions".into(), (true, "1.2".into()));
        plugins_v2.insert("ArkShop".into(), (true, "1.82".into()));
        plugins_v2.insert("DisabledTool".into(), (false, "1.0".into()));
        for attempt in 0..7u32 {
            let mut inputs = Inputs::proposed(&server, "Map -mods=18", ApiMode::Loader);
            inputs.plugins = Some(plugins_v2.clone());
            inputs.rcon = Some(27020);
            let id = lock(&engine.startup_review.book).insert(key, inputs.clone());
            engine
                .startup_review
                .spawned(id, inputs, (200 + attempt, Some(2000 + u64::from(attempt))));
            let mut loads = PluginLoads::new();
            loads.insert("Permissions".into(), ObservedLoad::Loaded);
            loads.insert("ArkShop".into(), ObservedLoad::Failed);
            assert!(lock(&engine.startup_review.book).ready_with_plugins(key, id, None, Some(loads)));
        }

        let verified = engine.last_verified_plugins(&server);
        assert_eq!(verified.get("Permissions").map(|(v, _)| v.as_str()), Some("1.2"));
        assert_eq!(verified.get("ArkShop").map(|(v, _)| v.as_str()), Some("1.81"));
        assert!(!verified.contains_key("DisabledTool"));

        let lines = engine.startup_comparison(&server);
        let joined = lines.join("\n");
        assert!(joined.contains("Game ready"), "{joined}");
        assert!(joined.contains("RCON unavailable or unanswered"), "{joined}");
        assert!(joined.contains("Managed plugins at launch: 2 enabled, 1 disabled"), "{joined}");
        assert!(joined.contains("Observed plugin loads: 1 loaded, 1 failed (ArkShop)"), "{joined}");
        assert!(joined.contains("retained separately from the last game-ready launch"), "{joined}");
        assert!(joined.contains("Plugin ArkShop 1.81 → 1.82"), "{joined}");
        assert!(joined.contains("Server plugins to undo or go back a version"), "{joined}");
    }

    #[test]
    fn bypass_failed_patch_and_incomplete_prelaunch_preserve_references_and_link_reviews() {
        let root = crate::paths::own_dir("startup-failed-patch");
        fs::create_dir_all(&*root).unwrap();
        let server = Server {
            folder: root.to_string_lossy().into_owned(),
            endpoint: "patch-map".into(),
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

        // Baseline: normal ready Loader run with verified plugin load and answered RCON.
        let mut baseline_plugins = PluginVersions::new();
        baseline_plugins.insert("Shop".into(), (true, "2.1".into()));
        let mut baseline = Inputs::proposed(&server, "Map -mods=18", ApiMode::Loader);
        baseline.build = Some(100);
        baseline.rcon = Some(27020);
        baseline.plugins = Some(baseline_plugins);
        let ok_id = lock(&engine.startup_review.book).insert(key, baseline.clone());
        engine.startup_review.spawned(ok_id, baseline, (10, Some(50)));
        engine.record_console_answer(&server, ok_id);
        let mut loads = PluginLoads::new();
        loads.insert("Shop".into(), ObservedLoad::Loaded);
        assert!(lock(&engine.startup_review.book).ready_with_plugins(key, ok_id, None, Some(loads)));

        // Bypass ready run must stay excluded from both normal and plugin references.
        let bypass_inputs = Inputs::proposed(&server, "Map -mods=18", ApiMode::Bypassed);
        let bypass_id = lock(&engine.startup_review.book).insert(key, bypass_inputs.clone());
        engine.startup_review.spawned(bypass_id, bypass_inputs, (11, Some(60)));
        assert!(lock(&engine.startup_review.book).ready(key, bypass_id, None));
        let bypass_text = engine.startup_comparison(&server).join("\n");
        assert!(bypass_text.contains("Bypass ready, excluded from references"), "{bypass_text}");
        assert!(bypass_text.contains("ArkAPI bypassed"), "{bypass_text}");

        // Incomplete pre-launch attempt (never spawned).
        let pre_inputs = Inputs::proposed(&server, "Map -mods=18", ApiMode::Loader);
        lock(&engine.startup_review.book).insert(key, pre_inputs);
        let pre_text = engine.startup_comparison(&server).join("\n");
        assert!(pre_text.contains("Incomplete pre-launch attempt"), "{pre_text}");
        assert!(pre_text.contains("RCON not tested"), "{pre_text}");

        // Failed patch post-spawn attempt (build changed, mod removed, plugin updated, RCON off, never ready).
        let mut patch_plugins = PluginVersions::new();
        patch_plugins.insert("Shop".into(), (true, "2.2".into()));
        let mut patch = Inputs::proposed(&server, "Map", ApiMode::Loader);
        patch.build = Some(101);
        patch.rcon = None;
        patch.plugins = Some(patch_plugins);
        let patch_id = lock(&engine.startup_review.book).insert(key, patch.clone());
        engine.startup_review.spawned(patch_id, patch, (12, Some(70)));

        let lines = engine.startup_comparison(&server);
        assert!(lines.len() <= 512);
        assert!(lines.iter().all(|l| l.len() <= 1024 && !l.chars().any(char::is_control)));
        let joined = lines.join("\n");
        assert!(joined.contains("Game readiness unconfirmed"), "{joined}");
        assert!(joined.contains("Earlier incomplete pre-launch attempt"), "{joined}");
        assert!(joined.contains("RCON disabled"), "{joined}");
        assert!(joined.contains("Observed plugin loads: unknown"), "{joined}");
        assert!(joined.contains("Game build 100 → 101"), "{joined}");
        assert!(joined.contains("Removed mod 18"), "{joined}");
        assert!(joined.contains("Plugin Shop 2.1 → 2.2"), "{joined}");
        assert!(joined.contains("open More, Roll back version for an older game build"), "{joined}");
        assert!(joined.contains("open Mods to inspect load order"), "{joined}");
        assert!(joined.contains("open Server plugins to undo or go back a version"), "{joined}");
        assert!(joined.contains("open Game settings editor and Launch options"), "{joined}");
        // Previous verified plugin version remains 2.1, never 2.2.
        assert_eq!(
            engine.last_verified_plugins(&server).get("Shop").map(|(v, _)| v.as_str()),
            Some("2.1")
        );
    }

    #[test]
    fn reused_pid_replacement_folder_lost_journal_and_hub_reopen_during_launch() {
        let root = crate::paths::own_dir("startup-reopen-and-edge-cases");
        let folder = root.join("install");
        fs::create_dir_all(&folder).unwrap();
        let journal = root.join("review.json");
        let server = Server {
            folder: folder.to_string_lossy().into_owned(),
            endpoint: "reopen-map".into(),
            ..Default::default()
        };
        let key = identity(&server);

        // Start a Loader launch with RCON disabled, persist journal before ready, then reopen Hub.
        let mut plugins = PluginVersions::new();
        plugins.insert("Shop".into(), (true, "2.1".into()));
        plugins.insert("Broken".into(), (true, "1.0".into()));
        let mut inputs = Inputs::proposed(&server, "Map -mods=40", ApiMode::Loader);
        inputs.rcon = None;
        inputs.plugins = Some(plugins);
        let first = History::open(Some(journal.clone()));
        let id = lock(&first.book).insert(key, inputs.clone());
        let started = std::time::SystemTime::now();
        first.spawned_at(id, inputs, (700, Some(900)), started);

        let reopened_history = History::open_for_servers(Some(journal.clone()), std::slice::from_ref(&server));
        let engine = Engine::new(
            Config {
                servers: vec![server.clone()],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        *lock(&engine.startup_review.book) = lock(&reopened_history.book).clone();

        // Reused PID with a different creation time cannot reattach.
        assert_eq!(engine.reattach_review(&server, (700, 901), "Map -mods=40", ApiMode::Loader), None);
        // Exact PID + creation time reattaches cleanly across Hub restart.
        assert_eq!(
            engine.reattach_review(&server, (700, 900), "Map -mods=40", ApiMode::Loader),
            Some(id)
        );
        #[cfg(feature = "desktop")]
        assert_eq!(engine.reattached_loader_start(id), Some(started));

        // Game reaches ready without loader log: stays unknown, never fabricated.
        assert!(lock(&engine.startup_review.book).ready_with_plugins(key, id, None, None));
        assert!(engine.last_verified_plugins(&server).is_empty());
        let before_log = engine.startup_comparison(&server).join("\n");
        assert!(before_log.contains("Game ready"), "{before_log}");
        assert!(before_log.contains("RCON disabled"), "{before_log}");
        assert!(before_log.contains("Observed plugin loads: unknown"), "{before_log}");

        // Wrong PID cannot record plugin load evidence; matching PID records clean load and ignores crash-marked plugin.
        let mut reports = std::collections::BTreeMap::new();
        reports.insert("Shop".into(), "Loaded");
        reports.insert("Broken".into(), "Loaded");
        let mut crash_markers = HashSet::new();
        crash_markers.insert("Broken".into());
        let loads = observed_from_reports(&reports, &crash_markers);
        assert!(!engine.record_observed_plugin_loads(&server, id, 701, loads.clone()));
        assert!(engine.record_observed_plugin_loads(&server, id, 700, loads));
        let verified = engine.last_verified_plugins(&server);
        assert_eq!(verified.get("Shop").map(|(v, _)| v.as_str()), Some("2.1"));
        assert!(!verified.contains_key("Broken"));

        // Replacing the install folder invalidates reattachment and hides old verified plugin state.
        fs::rename(&folder, root.join("old-install")).unwrap();
        fs::create_dir(&folder).unwrap();
        assert_eq!(engine.reattach_review(&server, (700, 900), "Map -mods=40", ApiMode::Loader), None);
        assert!(engine.last_verified_plugins(&server).is_empty());

        // Lost journal: deleting the file starts clean with no fabricated reference.
        fs::remove_file(&journal).unwrap();
        let lost = History::open_for_servers(Some(journal), std::slice::from_ref(&server));
        *lock(&engine.startup_review.book) = lock(&lost.book).clone();
        assert!(engine.last_verified_plugins(&server).is_empty());
        assert_eq!(
            engine.startup_comparison(&server),
            ["Start this map from Hub to collect its first reference."]
        );
    }

    #[test]
    fn mod_launch_warnings_skip_routine_starts_and_revision_tracks_every_change_and_bypass() {
        let root = crate::paths::own_dir("mod-launch-review");
        let folder = root.join("install");
        fs::create_dir_all(&folder).unwrap();
        let mut server = Server {
            folder: folder.to_string_lossy().into_owned(),
            endpoint: "mod-review-map".into(),
            mods: vec![10, 20],
            ..Default::default()
        };
        let engine = Engine::new(
            Config {
                servers: vec![server.clone()],
                ..Default::default()
            },
            false,
        );
        // No baseline yet: routine safe start has no warnings.
        assert!(engine.mod_launch_warnings(&server).is_empty());

        let key = identity(&server);
        let baseline = Inputs::proposed(&server, "Map -mods=10,20", ApiMode::Direct);
        let id = lock(&engine.startup_review.book).insert(key, baseline.clone());
        engine.startup_review.spawned(id, baseline, (1, Some(10)));
        assert!(lock(&engine.startup_review.book).ready(key, id, None));

        // Unchanged mods or purely added mods are routine safe starts.
        assert!(engine.mod_launch_warnings(&server).is_empty());
        server.mods.push(30);
        assert!(engine.mod_launch_warnings(&server).is_empty());

        // Removing a mod or reordering triggers actionable warnings, while default advisory leaves mod_start_hold None.
        server.mods = vec![20, 10];
        let reordered = engine.mod_launch_warnings(&server);
        assert_eq!(reordered.len(), 1);
        assert_eq!(reordered[0].code, "order");
        assert!(engine.mod_start_hold(&server).is_none());

        let rev1 = engine.mod_review_revision(&server).unwrap();
        assert!(engine.check_mod_review(&server, &rev1).is_ok());

        // Any mod edit invalidates the review revision.
        server.mods = vec![10];
        assert!(engine.check_mod_review(&server, &rev1).is_err());

        // Default advisory vs opt-in empty-list hold.
        server.mods.clear();
        let advisory = engine.mod_launch_warnings(&server);
        assert!(advisory.iter().any(|f| f.code == "empty" && f.severity == "warning"));
        assert!(engine.mod_start_hold(&server).is_none());
        let rev_advisory = engine.mod_review_revision(&server).unwrap();

        server.hold_empty_mods = true;
        assert!(engine.check_mod_review(&server, &rev_advisory).is_err());
        let held = engine.mod_launch_warnings(&server);
        assert!(held.iter().any(|f| f.code == "empty" && f.severity == "problem"));
        assert!(engine.mod_start_hold(&server).is_some());
        let rev_held = engine.mod_review_revision(&server).unwrap();
        assert!(engine.check_mod_review(&server, &rev_held).is_ok());

        // A successful bypass attempt advances latest.id and invalidates the prior approval.
        let bypass_id = engine.begin_start_review(0, &server, false, true, false).unwrap();
        engine
            .startup_review
            .spawned(bypass_id, Inputs::proposed(&server, "Map", ApiMode::Bypassed), (2, Some(20)));
        assert!(lock(&engine.startup_review.book).ready(key, bypass_id, None));
        assert!(engine.check_mod_review(&server, &rev_held).is_err());
        // The modded baseline and hold remain armed after a bypass.
        assert!(engine.mod_start_hold(&server).is_some());

        // Consuming an approval blocks replay even before another attempt is inserted.
        let rev_next = engine.mod_review_revision(&server).unwrap();
        assert!(engine.check_mod_review(&server, &rev_next).is_ok());
        engine.consume_start_review(&server, &rev_next);
        assert!(engine.check_mod_review(&server, &rev_next).is_err());

        // Replacing the installation folder invalidates single-start approval under opt-in hold.
        fs::rename(&folder, root.join("old-install")).unwrap();
        fs::create_dir(&folder).unwrap();
        assert!(engine.mod_review_revision(&server).is_none());
        assert!(engine
            .mod_launch_warnings(&server)
            .iter()
            .any(|f| f.code == "empty" && f.severity == "problem" && f.message.contains("single-start approval is unavailable")));
    }
}
