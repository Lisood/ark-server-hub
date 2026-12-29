//! Advisory only. A mirror result never changes a launch, a recovery claim or the files on disk.
use super::{lock, Engine, Server, State};
use crate::{hashing, net, notices::Tone, steam};
use chrono::{DateTime, Local};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

const FRESH: Duration = Duration::from_secs(300);
const RETRY: Duration = Duration::from_secs(60);
/// How long the last answer that ArkAPI has nothing for a build holds an update back once no mirror answers.
const MISSING_WAIT: Duration = Duration::from_secs(24 * 60 * 60);
const ZIP_LIMIT: u64 = 64 << 20;
const MAP_LIMIT: u64 = 128 << 20;
const FILES: [(&str, usize); 2] = [("cached_offsets.cache", 8), ("cached_bitfields.cache", 32)];
// Only contact known HTTPS cache origins. Config files can be imported from third parties.
const HOSTS: [&str; 4] = [
    "cdn.pelayori.com",
    "cdn.shadowhunter.co.za",
    "cdn.shadowhunter-systems.co.za",
    "cdn.fonzie.asia",
];

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Sources {
    hosts: Vec<&'static str>,
    skipped: bool,
}

fn sources(json: &serde_json::Value) -> Result<Sources, &'static str> {
    let settings = &json["settings"]["AutomaticCacheDownload"];
    if !settings.is_null() && !settings.is_object() {
        return Err("Check the automatic download settings in config.json.");
    }
    if settings.get("Enable").is_some_and(|v| v.as_bool() != Some(true)) {
        return Err("ArkAPI's automatic downloads are turned off in its config.json, so there is nothing to check.");
    }
    let mut result = Sources {
        hosts: Vec::new(),
        skipped: false,
    };
    let mut add = |url: &str| {
        let Some(host) = HOSTS
            .iter()
            .copied()
            .find(|host| url.trim_end_matches('/') == format!("https://{host}/cache"))
        else {
            result.skipped = true;
            return;
        };
        if !result.hosts.contains(&host) {
            result.hosts.push(host);
        }
    };
    let primary = settings
        .get("DownloadCacheURL")
        .map_or(Some("https://cdn.pelayori.com/cache/"), |v| v.as_str());
    add(primary.filter(|s| !s.is_empty()).ok_or("ArkAPI has no primary download URL.")?);
    if let Some(extra) = settings.get("DownloadCacheURLs") {
        for url in extra.as_array().ok_or("Invalid ArkAPI mirror list.")? {
            add(url.as_str().ok_or("Invalid ArkAPI mirror URL.")?);
        }
    } else {
        for host in &HOSTS[..3] {
            add(&format!("https://{host}/cache/"));
        }
    }
    if result.hosts.is_empty() {
        return Err("Only custom mirrors are configured. The Hub checks known ArkAPI mirrors only.");
    }
    Ok(result)
}

fn read_small(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    File::open(path)?.take(65537).read_to_end(&mut buf)?;
    if buf.len() > 65536 {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    Ok(buf)
}

// AsaApi 2.11 Cache.h::validateSerializedMap on Windows x64. No extraction or execution.
// One bounded buffer, with borrowed keys so the index doesn't duplicate the strings.
fn valid_map(mut data: &[u8], width: usize) -> bool {
    let mut keys = HashSet::new();
    while !data.is_empty() {
        let Some((size, tail)) = data.split_first_chunk::<8>() else {
            return false;
        };
        let len = u64::from_le_bytes(*size);
        if !(1..=1048576).contains(&len) || keys.len() >= 1_500_000 || tail.len() < len as usize + width {
            return false;
        }
        if !keys.insert(&tail[..len as usize]) {
            return false;
        }
        data = &tail[len as usize + width..];
    }
    !keys.is_empty()
}

fn cache_dir(root: &Path, key: &[u8], hash: &str) -> Option<PathBuf> {
    let text = std::str::from_utf8(key).ok()?.trim();
    if text.eq_ignore_ascii_case(hash) {
        return Some(root.into());
    }
    let meta: serde_json::Value = serde_json::from_str(text).ok()?;
    if meta["version"] != 1 || !meta["executable_hash"].as_str()?.eq_ignore_ascii_case(hash) {
        return None;
    }
    let name = meta.get("cache_directory").map_or(Some(""), |v| v.as_str())?;
    if name.is_empty() {
        return Some(root.into());
    }
    let dir = name.strip_prefix("generations/").or_else(|| name.strip_prefix("generations\\"))?;
    let mut parts = dir.split('-');
    if !parts.next()?.eq_ignore_ascii_case(hash) {
        return None;
    }
    for _ in 0..3 {
        let digits = parts.next()?;
        if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
    }
    parts.next().is_none().then(|| root.join("generations").join(dir))
}

#[derive(Clone, PartialEq, Eq)]
struct Stamp(PathBuf, u64, SystemTime);
fn stamp(path: &Path) -> Option<Stamp> {
    let m = fs::metadata(path).ok()?;
    (m.is_file() && m.len() > 0).then_some(Stamp(path.into(), m.len(), m.modified().ok()?))
}

#[derive(Default)]
struct Files {
    game: Option<(Stamp, String)>,
    verified: Option<[Stamp; 2]>,
}

impl Files {
    fn hash(&mut self, game: &Stamp, force: bool) -> Option<String> {
        if let Some((old, hash)) = &self.game {
            if !force && old == game {
                return Some(hash.clone());
            }
        }
        let (hash, size) = hashing::sha256_of(&mut File::open(&game.0).ok()?).ok()?;
        if size != game.1 || stamp(&game.0).as_ref() != Some(game) {
            return None;
        }
        self.game = Some((game.clone(), hash.clone()));
        Some(hash)
    }

    fn local(&mut self, root: &Path, hash: &str, force: bool) -> Option<[Stamp; 2]> {
        let key = read_small(&root.join("cached_key.cache")).ok()?;
        let dir = cache_dir(root, &key, hash)?;
        let maps = [stamp(&dir.join(FILES[0].0))?, stamp(&dir.join(FILES[1].0))?];
        if !force && self.verified.as_ref() == Some(&maps) {
            return Some(maps);
        }
        self.verified = None;
        for (file, (_, width)) in maps.iter().zip(FILES) {
            if file.1 > MAP_LIMIT {
                return None;
            }
            let mut data = Vec::with_capacity(file.1 as usize);
            File::open(&file.0).ok()?.take(file.1 + 1).read_to_end(&mut data).ok()?;
            if data.len() as u64 != file.1 || !valid_map(&data, width) {
                return None;
            }
        }
        self.verified = Some(maps.clone());
        Some(maps)
    }
}

fn verify_zip(bytes: &[u8]) -> bool {
    if bytes.len() as u64 > ZIP_LIMIT || !bytes.starts_with(b"PK\x03\x04") {
        return false;
    }
    let Ok(mut zip) = zip::ZipArchive::new(Cursor::new(bytes)) else {
        return false;
    };
    if !(2..=8).contains(&zip.len()) || zip.has_duplicate_names() {
        return false;
    }
    let mut seen = HashSet::new();
    let mut total = 0;
    for i in 0..zip.len() {
        let Ok(mut file) = zip.by_index(i) else { return false };
        let Ok(name) = file.name() else { return false };
        let name = name.into_owned();
        if file.size() > MAP_LIMIT || file.is_symlink() || !seen.insert(name.clone()) {
            return false;
        }
        total += file.size();
        if total > 256 << 20 {
            return false;
        }
        let mut data = Vec::with_capacity(file.size() as usize);
        let expected = file.size();
        if (&mut file).take(expected + 1).read_to_end(&mut data).is_err()
            || data.len() as u64 != expected
            || crc32fast::hash(&data) != file.crc32()
        {
            return false;
        }
        if let Some((_, width)) = FILES.iter().find(|(n, _)| *n == name) {
            if !valid_map(&data, *width) {
                return false;
            }
        } else if name != "cached_offsets.txt" && name != "cached_bitfields.txt" {
            return false;
        }
    }
    FILES.iter().all(|(name, _)| seen.contains(*name))
}

#[derive(Debug, Clone)]
pub(crate) struct Mirror {
    pub host: &'static str,
    pub ms: u128,
    pub result: Result<(), String>,
    pub verified: bool,
}

/// How a mirror says it has no file: the storage behind one of them refuses the question instead.
const ABSENT: [&str; 2] = ["No archive for this build (404)", "HTTP 403"];

fn request(host: &str, hash: &str, full: bool) -> Result<(), String> {
    let mut req = net::http()
        .get(format!("https://{host}/cache/{hash}.zip"))
        .header("Accept-Encoding", "identity")
        .header("User-Agent", "ark-server-hub");
    if !full {
        req = req.header("Range", "bytes=0-3");
    }
    let mut res = req
        .config()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(if full { 45 } else { 8 })))
        .build()
        .call()
        .map_err(|e| match e {
            ureq::Error::Timeout(_) => "Timed out",
            _ => "Connection failed",
        })?;
    match res.status().as_u16() {
        200 => {}
        206 if !full
            && res
                .headers()
                .get("Content-Range")
                .and_then(|h| h.to_str().ok())
                .is_some_and(|s| s.starts_with("bytes 0-3/")) => {}
        404 => return Err(ABSENT[0].into()),
        code => return Err(format!("HTTP {code}")),
    }
    if full {
        let bytes = res
            .body_mut()
            .with_config()
            .limit(ZIP_LIMIT)
            .read_to_vec()
            .map_err(|_| "Incomplete or oversized download")?;
        if !verify_zip(&bytes) {
            return Err("Archive failed validation".into());
        }
    } else {
        let mut header = [0; 4];
        res.body_mut()
            .as_reader()
            .read_exact(&mut header)
            .map_err(|_| "Incomplete response")?;
        if &header != b"PK\x03\x04" {
            return Err("Expected a ZIP file".into());
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Health {
    Healthy,
    Degraded,
    CacheOnly,
    Unavailable,
    Unknown,
}

#[derive(Debug, Clone)]
struct Remote {
    at: Instant,
    mirrors: Vec<Mirror>,
    full: bool,
}

impl Remote {
    fn health(&self, skipped: bool, local: bool) -> Health {
        let ok = self.mirrors.iter().filter(|m| m.result.is_ok()).count();
        if ok == 0 {
            if skipped {
                Health::Unknown
            } else if local {
                Health::CacheOnly
            } else {
                Health::Unavailable
            }
        } else if skipped || ok < self.mirrors.len() {
            Health::Degraded
        } else {
            Health::Healthy
        }
    }

    fn lifetime(&self) -> Duration {
        if self.mirrors.iter().all(|m| m.result.is_ok()) {
            FRESH
        } else {
            RETRY
        }
    }
}

fn probe(
    hash: &str,
    hosts: &[&'static str],
    full: bool,
    force: bool,
    failures: &mut HashMap<String, Instant>,
    mut fetch: impl FnMut(&str, bool) -> Result<(), String>,
) -> Remote {
    failures.retain(|_, at| at.elapsed() < Duration::from_secs(3600));
    let mut verified = false;
    let mut mirrors = Vec::new();
    for &host in hosts {
        let then = Instant::now();
        let mut result = fetch(host, false);
        let ms = then.elapsed().as_millis();
        let key = format!("{hash}/{host}");
        let failed = failures.get(&key);
        let mut checked = false;
        if result.is_ok() && ((full && !verified) || failed.is_some()) {
            if !force && failed.is_some_and(|at| at.elapsed() < Duration::from_secs(900)) {
                result = Err("Previous download failed. Select Check now to retry.".into());
            } else {
                result = fetch(host, true);
                if result.is_ok() {
                    failures.remove(&key);
                    checked = true;
                    verified = true;
                } else {
                    failures.insert(key, Instant::now());
                }
            }
        }
        mirrors.push(Mirror {
            host,
            result,
            ms,
            verified: checked,
        });
    }
    Remote {
        at: Instant::now(),
        mirrors,
        full,
    }
}

/// Whether ArkAPI can load on a game build that is downloaded and not installed yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Support {
    Ready,
    Missing,
    Unknown,
}

/// A mirror that has the installed build and not the new one has nothing for it yet. One that has neither may have
/// moved its files or lost them, so it says nothing.
fn support(hosts: &[&'static str], installed: &str, staged: &str, fetch: impl Fn(&str, &str) -> Result<(), String>) -> Support {
    let mut missing = false;
    for host in hosts {
        match fetch(host, staged) {
            Ok(()) => return Support::Ready,
            Err(why) if ABSENT.contains(&why.as_str()) => missing = missing || fetch(host, installed).is_ok(),
            Err(_) => {}
        }
    }
    if missing {
        Support::Missing
    } else {
        Support::Unknown
    }
}

/// When an update goes in though nobody can say whether ArkAPI has its build. A mirror that said it doesn't and is
/// down now has not taken that back, so the wait counts from that answer and is longer.
fn silent_until(old: Option<&super::ApiWait>, now: Instant) -> Instant {
    match old {
        Some(super::ApiWait { missing: Some(said), .. }) => *said + MISSING_WAIT,
        old => old.and_then(|wait| wait.until).unwrap_or(now + super::FAILED_UPDATE_WAIT),
    }
}

/// What was last worked out about builds that aren't installed yet.
#[derive(Default)]
pub(super) struct Ahead {
    files: HashMap<PathBuf, Files>,
    answers: HashMap<(String, String, Sources), (Instant, Support)>,
}

impl Ahead {
    fn support(&mut self, server: &Server, staged: &Path, fetch: impl Fn(&str, &str) -> Result<(), String>) -> Support {
        let raw = match read_small(&server.win64().join("config.json")) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => b"{}".to_vec(),
            Err(_) => return Support::Unknown,
        };
        let Ok(json) = serde_json::from_slice(&raw) else {
            return Support::Unknown;
        };
        // Its downloads are switched off or come from mirrors the Hub doesn't know, so no wait would ever end in an answer.
        let Ok(sources) = sources(&json) else {
            return Support::Ready;
        };
        let mut hash = |path: &Path| {
            let file = stamp(path)?;
            self.files.entry(path.into()).or_default().hash(&file, false)
        };
        let (Some(installed), Some(staged)) = (hash(&server.server_exe()), hash(staged)) else {
            return Support::Unknown;
        };
        if installed == staged {
            return Support::Ready;
        }
        self.answers.retain(|_, (at, _)| at.elapsed() < FRESH);
        let key = (installed, staged, sources);
        if let Some((_, known)) = self.answers.get(&key) {
            return *known;
        }
        let mut found = support(&key.2.hosts, &key.0, &key.1, fetch);
        if found == Support::Missing && key.2.skipped {
            // One of the owner's own mirrors may have it.
            found = Support::Unknown;
        }
        self.answers.insert(key, (Instant::now(), found));
        found
    }
}

/// ArkAPI from 2.11 on downloads its files for each game build. Its versions are plain numbers: 2.2 comes after 2.11.
pub(crate) fn downloads_cache(version: &str) -> bool {
    let number: Vec<_> = version.trim().trim_start_matches(['v', 'V']).split('.').take(2).collect();
    number.join(".").parse::<f32>().is_ok_and(|number| number >= 2.11)
}

#[derive(Debug, Clone)]
pub(crate) struct Report {
    pub state: Health,
    pub checked: DateTime<Local>,
    pub build: Option<String>,
    pub hash: String,
    pub local: bool,
    pub skipped: bool,
    pub mirrors: Vec<Mirror>,
    pub problem: Option<&'static str>,
    due: Instant,
}

impl Report {
    fn unknown(reason: &'static str) -> Self {
        Self {
            state: Health::Unknown,
            checked: Local::now(),
            build: None,
            hash: String::new(),
            local: false,
            skipped: false,
            mirrors: Vec::new(),
            problem: Some(reason),
            due: Instant::now() + RETRY,
        }
    }
    pub fn expired(&self) -> bool {
        Instant::now() >= self.due
    }
    fn recovered(&self, old: &Self) -> bool {
        !self.hash.is_empty()
            && self.hash == old.hash
            && self.mirrors.iter().map(|m| m.host).eq(old.mirrors.iter().map(|m| m.host))
            && ((matches!(old.state, Health::CacheOnly | Health::Unavailable) && matches!(self.state, Health::Healthy | Health::Degraded))
                || (old.state == Health::Degraded && self.state == Health::Healthy))
    }
}

#[derive(Default)]
struct Checks {
    files: HashMap<String, Files>,
    remote: HashMap<(String, Sources), Remote>,
    // Remember failed full downloads separately so a four-byte header cannot clear a corrupt ZIP.
    failed_download: HashMap<String, Instant>,
}

impl Checks {
    fn check(&mut self, server: &Server, force: bool) -> Result<Report, &'static str> {
        let win = server.win64();
        if !win.join("AsaApiLoader.exe").is_file() {
            return Err("Install ArkAPI to check its cache downloads.");
        }
        let game = stamp(&server.server_exe()).ok_or("Install the game server to check this build.")?;
        let config = win.join("config.json");
        let raw = match read_small(&config) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => b"{}".to_vec(),
            Err(_) => return Err("Could not read ArkAPI config.json."),
        };
        let json = serde_json::from_slice(&raw).map_err(|_| "Could not parse ArkAPI config.json.")?;
        let sources = sources(&json);
        let files = self.files.entry(server.folder.clone()).or_default();
        let hash = files
            .hash(&game, force)
            .ok_or("Could not confirm the game executable. Check again after updating.")?;
        let root = win.join("ArkApi/Cache");
        let local = files.local(&root, &hash, force);
        let build = steam::installed_build(Path::new(&server.folder)).filter(|s| s.len() <= 20 && s.bytes().all(|c| c.is_ascii_digit()));
        let sources = match sources {
            Ok(s) => s,
            Err(reason) => {
                return Ok(Report {
                    build,
                    hash,
                    local: local.is_some(),
                    ..Report::unknown(reason)
                })
            }
        };
        // An idle server may have no cache for days. Verify a full ZIP on the first miss
        // and on recovery, without downloading it every five minutes.
        self.remote.retain(|_, r| r.at.elapsed() < Duration::from_secs(3600));
        let key = (hash.clone(), sources.clone());
        let previous = self.remote.get(&key);
        let full = force || previous.map_or(local.is_none(), |r| r.mirrors.iter().all(|m| m.result.is_err()));
        // Manual checks refresh the entire proof after a short double-click cooldown.
        // Never carry a verified flag across a fresh header response.
        let r = if let Some(old) =
            previous.filter(|r| r.at.elapsed() < r.lifetime() && (!force || (r.full && r.at.elapsed() < Duration::from_secs(20))))
        {
            old.clone()
        } else {
            let r = probe(&hash, &sources.hosts, full, force, &mut self.failed_download, |host, download| {
                request(host, &hash, download)
            });
            self.remote.insert(key, r.clone());
            r
        };
        if stamp(&game.0).as_ref() != Some(&game)
            || files.local(&root, &hash, false) != local
            || read_small(&config).map_or_else(|e| e.kind() != std::io::ErrorKind::NotFound || raw != b"{}", |now| now != raw)
        {
            return Err("Game or cache files changed during the check. Please check again.");
        }
        Ok(Report {
            state: r.health(sources.skipped, local.is_some()),
            checked: Local::now() - chrono::Duration::from_std(r.at.elapsed()).unwrap_or_default(),
            hash,
            build,
            local: local.is_some(),
            skipped: sources.skipped,
            due: r.at + r.lifetime(),
            mirrors: r.mirrors,
            problem: None,
        })
    }
}

#[derive(Default)]
pub(super) struct Monitor {
    reports: HashMap<String, Report>,
    queue: VecDeque<(Server, bool)>,
    active: Option<String>,
    checks: Checks,
}

impl Engine {
    /// The profiles on this install that load plugins through an ArkAPI that downloads its files.
    fn api_users(&self, server: &Server) -> Vec<usize> {
        if !server.installed() || !server.win64().join("AsaApiLoader.exe").is_file() {
            return Vec::new();
        }
        let mut users = self.on_install(&server.folder);
        let config = self.config();
        users.retain(|i| {
            config
                .servers
                .get(*i)
                .is_some_and(|s| s.use_server_api && downloads_cache(&s.api_version))
        });
        users
    }

    pub(super) fn uses_api(&self, server: &Server) -> bool {
        !self.api_users(server).is_empty()
    }

    /// Whether the update in `cache` may go in by itself. Not while ArkAPI has nothing for its game build, nor, for
    /// a few hours, while nobody can say. Reads the game's program and asks the mirrors, so never on the window's thread.
    pub(super) fn api_allows_update(&self, index: usize, server: &Server, cache: &Path) -> bool {
        self.api_allows_update_by(index, server, cache, |host, hash| request(host, hash, false))
    }

    fn api_allows_update_by(&self, index: usize, server: &Server, cache: &Path, fetch: impl Fn(&str, &str) -> Result<(), String>) -> bool {
        let users = self.api_users(server);
        let found = if users.is_empty() {
            Support::Ready
        } else {
            lock(&self.api_ahead).support(server, &cache.join(steam::SERVER_PROGRAM), fetch)
        };
        let build = steam::installed_build(cache);
        let on_it = self.on_install(&server.folder);
        let now = Instant::now();
        let (mut waits, mut tell) = (false, false);
        {
            let mut live = self.live();
            for i in on_it {
                let Some(entry) = live.get_mut(i) else { continue };
                let old = entry.api_wait.take().filter(|wait| wait.build == build);
                let missing = match found {
                    Support::Ready => continue,
                    Support::Missing => Some(now),
                    Support::Unknown => old.as_ref().and_then(|wait| wait.missing),
                };
                let until = (found == Support::Unknown).then(|| silent_until(old.as_ref(), now));
                let told = old.is_some_and(|wait| wait.told);
                if until.is_none_or(|until| now < until) {
                    waits = true;
                    tell |= i == index && until.is_none() && !told;
                    let again = now + super::API_RECHECK;
                    entry.next_update_check = Some(until.map_or(again, |until| until.min(again)));
                }
                entry.api_wait = Some(super::ApiWait {
                    build: build.clone(),
                    until,
                    missing,
                    checked: now,
                    peers: users.iter().any(|user| *user != i),
                    told: told || until.is_none(),
                });
            }
        }
        if tell {
            let text = "Update waiting. ArkAPI doesn't support the new game build yet.";
            self.note(index, text);
            self.alert(server, super::Alert::Failed, Some(text), super::Tone::Leave);
        }
        !waits
    }

    pub(crate) fn api_health_status(&self, server: &Server) -> (bool, Option<Report>) {
        let monitor = lock(&self.api_health);
        let pending = monitor.active.as_ref() == Some(&server.folder) || monitor.queue.iter().any(|(s, _)| s.folder == server.folder);
        (pending, monitor.reports.get(&server.folder).cloned())
    }

    /// Whether every download site said it has nothing for the installed build. One that can't be reached says
    /// nothing about it.
    pub(crate) fn api_build_missing(&self, server: &Server) -> bool {
        server.use_server_api
            && lock(&self.api_health).reports.get(&server.folder).is_some_and(|report| {
                report.state == Health::Unavailable
                    && report
                        .mirrors
                        .iter()
                        .all(|mirror| mirror.result.as_ref().is_err_and(|why| ABSENT.contains(&why.as_str())))
            })
    }

    pub(crate) fn monitor_api_health(self: &Arc<Self>, index: usize, server: &Server) {
        if !Self::API_BYPASS_SUPPORTED || server.folder.is_empty() || !downloads_cache(&server.api_version) {
            return;
        }
        let Some(state) = self.state_of(index) else { return };
        if state.is_steam_job() || state == State::Busy {
            lock(&self.api_health).reports.remove(&server.folder);
        } else if matches!(state, State::Running | State::Stopped)
            && (server.use_server_api
                || lock(&self.api_health)
                    .reports
                    .get(&server.folder)
                    .is_some_and(|r| matches!(r.state, Health::Unavailable | Health::CacheOnly)))
        {
            self.check_api_health(server, false);
        }
    }

    pub(crate) fn check_api_health(self: &Arc<Self>, server: &Server, force: bool) {
        let mut monitor = lock(&self.api_health);
        if !Self::API_BYPASS_SUPPORTED
            || !downloads_cache(&server.api_version)
            || server.folder.trim().is_empty()
            || monitor.active.as_ref() == Some(&server.folder)
            || (!force && monitor.reports.get(&server.folder).is_some_and(|r| !r.expired()))
        {
            return;
        }
        if let Some((_, full)) = monitor.queue.iter_mut().find(|(s, _)| s.folder == server.folder) {
            *full |= force;
            return;
        }
        if monitor.active.is_some() {
            if force {
                monitor.queue.push_front((server.clone(), true));
            } else {
                monitor.queue.push_back((server.clone(), false));
            }
            return;
        }
        monitor.active = Some(server.folder.clone());
        let checks = std::sync::Arc::new(std::sync::Mutex::new(Some(std::mem::take(&mut monitor.checks))));
        let worker_checks = std::sync::Arc::clone(&checks);
        let mut next = (server.clone(), force);
        let weak = Arc::downgrade(self);
        // One worker keeps hashing, validation and all network waits off the UI and supervisor.
        let start = std::thread::Builder::new().name("arkapi-health".into()).spawn(move || {
            let mut checks = lock(&worker_checks).take().unwrap_or_default();
            loop {
                let (server, force) = next;
                let Some(engine) = weak.upgrade() else { return };
                let current = || {
                    let config = engine.config();
                    let index = config.servers.iter().position(|s| {
                        s.folder == server.folder
                            && s.endpoint == server.endpoint
                            && s.api_version == server.api_version
                            && (force || s.use_server_api == server.use_server_api)
                    })?;
                    let state = engine.state_of(index)?;
                    (!state.is_steam_job() && state != State::Busy).then_some(())
                };
                let report = current().map(|_| {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| checks.check(&server, force)))
                        .unwrap_or(Err("The CDN check stopped unexpectedly."))
                        .unwrap_or_else(Report::unknown)
                });
                let valid = current().is_some();
                let mut monitor = lock(&engine.api_health);
                let mut notify = false;
                if let Some(report) = report.filter(|_| valid) {
                    notify = monitor.reports.get(&server.folder).is_some_and(|old| report.recovered(old));
                    monitor.reports.insert(server.folder.clone(), report);
                }
                let queued = monitor.queue.pop_front();
                monitor.active = queued.as_ref().map(|(s, _)| s.folder.clone());
                if queued.is_none() {
                    monitor.checks = std::mem::take(&mut checks);
                }
                drop(monitor);
                if notify {
                    engine.notify(
                        Some(&server),
                        Tone::Good,
                        "ArkAPI cache downloads are reachable again for the installed game build. No server settings were changed.",
                    );
                }
                let Some(job) = queued else { break };
                next = job;
            }
        });
        if start.is_err() {
            if let Some(restored) = lock(&checks).take() {
                monitor.checks = restored;
            }
            monitor.active = None;
            monitor
                .reports
                .insert(server.folder.clone(), Report::unknown("Could not start the CDN check."));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_build_is_missing_only_when_every_source_says_so() {
        let server = Server {
            folder: "X:/shared".into(),
            use_server_api: true,
            ..Server::default()
        };
        let engine = Engine::new(crate::config::Config::default(), false);
        assert!(!engine.api_build_missing(&server), "not looked at yet");
        let found = |state: Health, results: &[Result<(), &str>]| {
            let mirrors = results.iter().map(|result| Mirror {
                host: HOSTS[0],
                ms: 1,
                result: result.map_err(str::to_owned),
                verified: false,
            });
            let report = Report {
                state,
                mirrors: mirrors.collect(),
                ..Report::unknown("")
            };
            lock(&engine.api_health).reports.insert(server.folder.clone(), report);
            engine.api_build_missing(&server)
        };
        assert!(found(Health::Unavailable, &[Err(ABSENT[0]), Err(ABSENT[1])]));
        assert!(
            !found(Health::Unavailable, &[Err(ABSENT[0]), Err("Timed out")]),
            "one that didn't answer may have it"
        );
        assert!(!found(Health::Unknown, &[Err(ABSENT[0])]));
        assert!(found(Health::Unavailable, &[Err(ABSENT[0])]));
        let without = Server {
            use_server_api: false,
            ..server.clone()
        };
        assert!(!engine.api_build_missing(&without), "it doesn't use ArkAPI");
    }

    fn map(width: usize) -> Vec<u8> {
        [1u64.to_le_bytes().as_slice(), b"a", &vec![0; width]].concat()
    }

    #[test]
    fn a_mirror_that_said_no_and_went_silent_is_waited_for_a_day_and_others_three_hours() {
        let hours = |h: u64| Duration::from_secs(h * 60 * 60);
        // Far from the clock's start, so it can go back too.
        let said = Instant::now() + hours(1000);
        let wait = |until, missing| super::super::ApiWait {
            build: Some("5".into()),
            until,
            missing,
            checked: said,
            peers: false,
            told: false,
        };
        let refused = wait(None, Some(said));
        for now in [said, said + hours(23), said + hours(30), said - hours(48)] {
            assert_eq!(silent_until(Some(&refused), now), said + hours(24), "whatever the time is now");
        }
        // It keeps to that answer once the silence is noted, and the next answer counts afresh.
        let silent = wait(Some(said + hours(24)), Some(said));
        assert_eq!(silent_until(Some(&silent), said + hours(5)), said + hours(24));
        let again = wait(None, Some(said + hours(5)));
        assert_eq!(silent_until(Some(&again), said + hours(6)), said + hours(29));

        // Nobody ever gave a clear answer.
        assert_eq!(silent_until(None, said), said + hours(3));
        let never = wait(Some(said + hours(3)), None);
        for now in [said + hours(2), said + hours(9), said - hours(48)] {
            assert_eq!(silent_until(Some(&never), now), said + hours(3));
        }
    }

    #[test]
    fn only_configured_known_origins_are_contacted() {
        use serde_json::json;
        assert_eq!(sources(&json!({})).unwrap().hosts, HOSTS[..3]);
        let config = |v| json!({"settings":{"AutomaticCacheDownload":v}});
        let selected = sources(&config(json!({"DownloadCacheURL":"https://cdn.fonzie.asia/cache",
            "DownloadCacheURLs":["https://cdn.fonzie.asia/cache/","https://cdn.pelayori.com/cache/","https://cdn.pelayori.com@localhost/cache/"]}))).unwrap();
        assert_eq!(selected.hosts, [HOSTS[3], HOSTS[0]]);
        assert!(selected.skipped);
        assert!(sources(&config(json!({"Enable":false}))).is_err());
        assert!(sources(&config(json!({"DownloadCacheURL":"http://localhost/cache","DownloadCacheURLs":[]}))).is_err());
    }

    #[test]
    fn later_versions_download_their_files_too() {
        for version in ["2.11", "v2.11", "2.12", "2.11.3", "2.2", "3", "3.0"] {
            assert!(downloads_cache(version), "{version}");
        }
        for version in ["", "2.1", "2.10", "1.99", "2.x", "latest"] {
            assert!(!downloads_cache(version), "{version}");
        }
    }

    #[test]
    fn a_build_is_missing_only_where_the_installed_one_is_there() {
        let answer = |old: &'static [&'static str], new: &'static [&'static str], absent: &'static str| {
            support(&HOSTS[..3], "old", "new", move |host, hash| {
                let has = if hash == "new" { new } else { old };
                if has.contains(&host) {
                    Ok(())
                } else {
                    Err(absent.to_string())
                }
            })
        };
        let all = &HOSTS[..3];
        assert_eq!(answer(all, &HOSTS[2..3], ABSENT[0]), Support::Ready, "one mirror is enough");
        assert_eq!(answer(all, &[], ABSENT[0]), Support::Missing);
        assert_eq!(answer(&HOSTS[1..2], &[], ABSENT[1]), Support::Missing);
        assert_eq!(
            answer(&[], &[], ABSENT[0]),
            Support::Unknown,
            "it doesn't know the installed build either"
        );
        assert_eq!(answer(all, &[], "timed out"), Support::Unknown);
    }

    #[test]
    fn an_update_waits_for_arkapi_and_never_for_ever() {
        let root = crate::paths::own_dir("api-ahead");
        let server = Server {
            endpoint: "a".into(),
            folder: root.0.join("server").display().to_string(),
            use_server_api: true,
            auto_update: true,
            api_version: "2.12".into(),
            ..Server::default()
        };
        let cache = root.0.join("cache");
        for (folder, exe, build) in [
            (root.0.join("server"), server.server_exe(), 4),
            (cache.clone(), cache.join(steam::SERVER_PROGRAM), 5),
        ] {
            fs::create_dir_all(exe.parent().unwrap()).unwrap();
            fs::create_dir_all(folder.join("steamapps")).unwrap();
            fs::write(&exe, format!("build {build}")).unwrap();
            fs::write(
                folder.join("steamapps/appmanifest_2430930.acf"),
                format!("\"buildid\"\t\t\"{build}\"\n"),
            )
            .unwrap();
        }
        let sibling = Server {
            endpoint: "b".into(),
            use_server_api: false,
            ..server.clone()
        };
        let engine = Engine::new(
            crate::config::Config {
                servers: vec![server.clone(), sibling],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        let old = hashing::sha256_of(&mut &b"build 4"[..]).unwrap().0;
        let asked = std::cell::Cell::new(0);
        let missing = |_: &str, hash: &str| {
            asked.set(asked.get() + 1);
            if hash == old {
                Ok(())
            } else {
                Err(ABSENT[0].to_string())
            }
        };
        let down = |_: &str, _: &str| Err("timed out".to_string());
        let waits = || {
            let config = engine.config();
            let live = engine.live();
            [0, 1].map(|i| live[i].update_waits(&config.servers[i]))
        };
        assert!(
            engine.api_allows_update_by(0, &server, &cache, missing),
            "without ArkAPI nothing changes"
        );
        assert_eq!(asked.get(), 0);
        fs::write(server.win64().join("AsaApiLoader.exe"), "x").unwrap();

        assert!(!engine.api_allows_update_by(0, &server, &cache, missing));
        assert_eq!(waits(), [true, true], "both run from the files it would replace");
        assert!(engine.live()[0].next_update_check.is_some());
        let alerts = || engine.live()[0].log.iter().filter(|line| line.contains("Update waiting")).count();
        assert_eq!(alerts(), 1);
        let before = asked.get();
        assert!(!engine.api_allows_update_by(0, &server, &cache, missing));
        assert_eq!(
            (alerts(), asked.get()),
            (1, before),
            "told once, and the mirrors aren't asked again"
        );
        engine.live()[0].update_available = true;
        assert!(!engine.live()[0].update_due(&server), "Start uses the old build");
        engine.config().servers[0].use_server_api = false;
        assert!(!waits()[0], "with Load plugins off nothing waits");
        engine.config().servers[0].use_server_api = true;

        // Nobody ever could say: it waits a few hours for that build, and then goes ahead.
        *lock(&engine.api_ahead) = Ahead::default();
        engine.live().iter_mut().for_each(|entry| entry.api_wait = None);
        assert!(!engine.api_allows_update_by(0, &server, &cache, down));
        let until = engine.live()[0].api_wait.as_ref().unwrap().until.expect("it ends by itself");
        assert!(!engine.api_allows_update_by(0, &server, &cache, down));
        assert_eq!(
            engine.live()[0].api_wait.as_ref().unwrap().until,
            Some(until),
            "asking again doesn't put it off"
        );
        for entry in engine.live().iter_mut() {
            entry.api_wait.as_mut().unwrap().until = Some(Instant::now());
        }
        assert!(engine.api_allows_update_by(0, &server, &cache, down));
        assert_eq!(waits(), [false, false]);
        assert!(engine.api_allows_update_by(0, &server, &cache, down), "and stays so");

        // Once a mirror said there is nothing for it, silence since is no reason to go ahead sooner.
        *lock(&engine.api_ahead) = Ahead::default();
        assert!(!engine.api_allows_update_by(0, &server, &cache, missing));
        assert_eq!(engine.live()[0].api_wait.as_ref().unwrap().until, None);
        *lock(&engine.api_ahead) = Ahead::default();
        assert!(!engine.api_allows_update_by(0, &server, &cache, down));
        let left = engine.live()[0].api_wait.as_ref().unwrap().until.unwrap() - Instant::now();
        assert!(left > Duration::from_secs(23 * 60 * 60), "{left:?}");

        // ArkAPI has the build.
        *lock(&engine.api_ahead) = Ahead::default();
        assert!(engine.api_allows_update_by(0, &server, &cache, |_, _| Ok(())));
        assert!(engine.live().iter().all(|entry| entry.api_wait.is_none()));

        // Downloads switched off in ArkAPI's own settings, so no answer would ever come.
        *lock(&engine.api_ahead) = Ahead::default();
        fs::write(
            server.win64().join("config.json"),
            r#"{"settings":{"AutomaticCacheDownload":{"Enable":false}}}"#,
        )
        .unwrap();
        assert!(engine.api_allows_update_by(0, &server, &cache, missing));
    }

    #[test]
    fn cache_requires_matching_build_safe_generation_and_two_valid_maps() {
        let dir = crate::paths::own_dir("api-health-map");
        let root = &dir.0;
        let hash = "a".repeat(64);
        let meta = |s| serde_json::to_vec(&serde_json::json!({"version":1,"executable_hash":hash,"cache_directory":s})).unwrap();
        assert!(cache_dir(root, &meta("generations/../../outside"), &hash).is_none());
        assert!(cache_dir(root, &meta(""), &"b".repeat(64)).is_none());
        assert_eq!(cache_dir(root, hash.as_bytes(), &hash).as_ref(), Some(root));
        let generation = format!("generations/{hash}-1-2-3");
        let folder = root.join(&generation);
        fs::create_dir_all(&folder).unwrap();
        fs::write(root.join("cached_key.cache"), meta(&generation)).unwrap();
        let mut check = Files::default();
        fs::write(folder.join(FILES[0].0), map(8)).unwrap();
        assert!(check.local(root, &hash, false).is_none());
        fs::write(folder.join(FILES[1].0), map(32)).unwrap();
        assert!(check.local(root, &hash, false).is_some());
        fs::write(folder.join(FILES[1].0), map(8)).unwrap();
        assert!(check.local(root, &hash, false).is_none());
        assert!(!valid_map(&[map(8), map(8)].concat(), 8));
        assert!(!valid_map(&u64::MAX.to_le_bytes(), 8));
    }

    #[test]
    fn corrupt_downloads_and_incomplete_archives_are_rejected() {
        use std::io::Write;
        let archive = |entries: &[(&str, usize)]| {
            let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
            for &(name, width) in entries {
                writer
                    .start_file(
                        name,
                        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
                    )
                    .unwrap();
                writer.write_all(&map(width)).unwrap();
            }
            writer.finish().unwrap().into_inner()
        };
        let mut bytes = archive(&FILES);
        assert!(verify_zip(&bytes));
        let location = bytes.windows(17).position(|data| data == map(8)).unwrap();
        bytes[location + 12] ^= 1;
        assert!(!verify_zip(&bytes));
        assert!(!verify_zip(&archive(&FILES[..1])));
        assert!(!verify_zip(&archive(&[FILES[0], (FILES[1].0, 8)])));
        assert!(!verify_zip(&archive(&[FILES[0], FILES[1], ("../other", 8)])));
        assert!(!verify_zip(b"<html>unavailable</html>"));
    }

    #[test]
    fn outage_states_and_first_good_mirror_are_distinct() {
        let mut failures = HashMap::new();
        let failed = probe("a", &HOSTS, true, false, &mut failures, |_, _| Err("404".into()));
        assert_eq!(failed.health(false, false), Health::Unavailable);
        assert_eq!(failed.health(false, true), Health::CacheOnly);
        assert_eq!(failed.health(true, false), Health::Unknown);
        assert_eq!(failed.lifetime(), RETRY);
        let mut downloads = 0;
        let degraded = probe("a", &HOSTS, true, false, &mut failures, |host, full| {
            if full {
                downloads += 1;
                if host == HOSTS[0] {
                    return Err("bad archive".into());
                }
            }
            Ok(())
        });
        assert_eq!(downloads, 2);
        assert!(degraded.mirrors[1].verified);
        assert_eq!(degraded.health(false, false), Health::Degraded);
        let cooldown = probe("a", &HOSTS, false, false, &mut failures, |_, full| {
            assert!(!full);
            Ok(())
        });
        assert_eq!(cooldown.health(false, true), Health::Degraded);
        let retry = probe("a", &HOSTS, true, true, &mut failures, |_, _| Ok(()));
        assert!(retry.mirrors[0].verified && failures.is_empty());
        let healthy = probe("a", &HOSTS, false, false, &mut failures, |_, full| {
            assert!(!full);
            Ok(())
        });
        assert_eq!(healthy.health(false, true), Health::Healthy);
        assert_eq!(healthy.lifetime(), FRESH);
        let old = Report {
            state: Health::CacheOnly,
            hash: "build".into(),
            mirrors: failed.mirrors,
            ..Report::unknown("test")
        };
        let mut new = Report {
            state: Health::Healthy,
            hash: "build".into(),
            mirrors: healthy.mirrors,
            ..Report::unknown("test")
        };
        assert!(new.recovered(&old));
        assert!(!new.recovered(&new));
        new.hash = "changed".into();
        assert!(!new.recovered(&old));
    }

    #[test]
    #[ignore = "Manual read-only check of a local ArkAPI 2.11 installation and its configured public mirrors"]
    fn live_installed_build() {
        let server = Server {
            folder: std::env::var("ARKAPI_CHECK_FOLDER").expect("Set ARKAPI_CHECK_FOLDER"),
            ..Server::default()
        };
        let report = Checks::default().check(&server, true).unwrap();
        println!("{report:#?}");
        // Optional preflight of a staged executable. Read its bytes without ever running it.
        if let Some(path) = std::env::var_os("ARKAPI_CHECK_CANDIDATE") {
            let (hash, _) = hashing::sha256_of(&mut File::open(path).unwrap()).unwrap();
            let hosts: Vec<_> = report.mirrors.iter().map(|m| m.host).collect();
            assert!(!hosts.is_empty());
            let candidate = probe(&hash, &hosts, true, true, &mut HashMap::new(), |host, full| {
                request(host, &hash, full)
            });
            println!("Staged build {hash}: {candidate:#?}");
        }
    }
}
