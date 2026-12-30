//! Builds the ASA server command line.
use crate::config::Server;
use crate::events;
use std::path::{Path, PathBuf};

const LOGS_KEPT: usize = 50;
const ADMIN_REFRESH_SECONDS: u32 = 30;
pub const BROADCAST_MOD_ID: u64 = 950341;
pub const BROADCAST_MOD_COMMAND: &str = "ScriptCommand BroadcastMessage";
/// This map only works with its mod, which isn't something a user should have to know.
const CLUB_ARK_MAP: &str = "BobsMissions_WP";
const CLUB_ARK_MOD: u64 = 1005639;
const FIREWALL_RULE: &str = "name=ASA Dedicated Server";
/// Most characters of one on-screen notice.
const NOTICE_MOST: usize = 300;

/// The console command that shows `message` as a broadcast on this server.
pub fn broadcast(s: &Server, message: &str) -> String {
    let verb = if s.broadcast_mod {
        s.broadcast_command.as_str()
    } else {
        "Broadcast"
    };
    format!("{verb} {message}")
}

/// The console command that tells players `text`: chat, or an Advanced Messages notification
/// (screen 0, 30 s, 60 size, yellow) when the server has that plugin switched on.
pub fn chat(s: &Server, text: &str) -> String {
    if !s.advanced_messages {
        return format!("ServerChat {text}");
    }
    // The text sits inside double quotes, so a quote or line break would end the command early.
    // A notice is read at a glance, and a very long one would only fill the screen.
    let text: String = text
        .replace('"', "'")
        .replace(['\r', '\n'], " ")
        .chars()
        .take(NOTICE_MOST)
        .collect();
    format!("am.sendnotification 0 \"{text}\" 30 60 255 255 0 /Game/PrimalEarth/UI/Inventory/Textures/IconToolTip.IconToolTip")
}

/// The server as it should launch now: after a scheduled restart, the respawn flag goes in once.
pub fn for_start(s: &Server, respawn_once: bool) -> Server {
    Server {
        force_respawn_dinos: s.force_respawn_dinos || respawn_once,
        ..s.clone()
    }
}

/// Whether a server's starts let the game fetch mod updates: its launch line holds -automanagedmods,
/// from the option or its own arguments, and no custom argument replaced it.
pub fn fetches_mods(s: &Server) -> bool {
    line_fetches_mods(&split_args(&arguments(s)))
}

fn line_fetches_mods(args: &[String]) -> bool {
    args.iter()
        .rev()
        .find_map(|arg| {
            let key = arg.split_once('=').map_or(arg.as_str(), |(key, _)| key);
            key.eq_ignore_ascii_case("-automanagedmods")
                .then(|| arg.eq_ignore_ascii_case("-automanagedmods"))
        })
        .unwrap_or(false)
}

/// The mods a run's command line loads, and which of them as -dev, if it lets the game fetch them
/// (-automanagedmods). Custom arguments replace the -mods= made here, so the line used is what counts.
pub fn managed_mods(line: &str) -> Option<(Vec<u64>, Vec<u64>)> {
    let args = split_args(line);
    line_fetches_mods(&args).then(|| applied_mods(&args))
}

/// Both launch lists contribute loaded IDs. The last flag for each list wins, and a dev marker
/// from either list survives the union (a generated passive list repeats the ordinary ID).
pub(crate) fn applied_mods(args: &[String]) -> (Vec<u64>, Vec<u64>) {
    let mut lists = [None, None];
    for arg in args {
        if let Some((flag, value)) = arg.split_once('=') {
            if flag.eq_ignore_ascii_case("-mods") {
                lists[0] = Some(value);
            } else if flag.eq_ignore_ascii_case("-passivemods") {
                lists[1] = Some(value);
            }
        }
    }
    let (mut ids, mut dev) = (Vec::new(), Vec::new());
    let (mut seen, mut dev_seen) = (std::collections::HashSet::new(), std::collections::HashSet::new());
    for (id, is_dev) in lists.into_iter().flatten().flat_map(mod_items) {
        if seen.insert(id) {
            ids.push(id);
        }
        if is_dev && dev_seen.insert(id) {
            dev.push(id);
        }
    }
    (ids, dev)
}

/// A mod the next start loads.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub(crate) struct ResolvedMod {
    pub id: u64,
    pub passive: bool,
    pub dev: bool,
}

/// The mods a launch line loads, in its order. Custom arguments can replace the profile's list, so the line is
/// what counts.
pub(crate) fn resolved_mods(line: &str) -> Vec<ResolvedMod> {
    let args = split_args(line);
    let (ids, dev) = applied_mods(&args);
    let passive: std::collections::HashSet<u64> = args
        .iter()
        .rev()
        .filter_map(|arg| arg.split_once('='))
        .find(|(flag, _)| flag.eq_ignore_ascii_case("-passivemods"))
        .map(|(_, list)| mod_items(list).map(|(id, _)| id).collect())
        .unwrap_or_default();
    ids.into_iter()
        .map(|id| ResolvedMod {
            id,
            passive: passive.contains(&id),
            dev: dev.contains(&id),
        })
        .collect()
}

/// The ids in a -mods= or -passivemods= list, and whether each is marked -dev. The whole list or
/// one id may be quoted.
pub(crate) fn mod_items(list: &str) -> impl Iterator<Item = (u64, bool)> + '_ {
    list.trim().trim_matches('"').split(',').filter_map(|item| {
        let item = item.trim().trim_matches('"').trim();
        let (id, is_dev) = item.strip_suffix("-dev").map_or((item, false), |id| (id, true));
        id.parse::<u64>().ok().map(|id| (id, is_dev))
    })
}

/// Where a server really listens, and the cluster and mods it really uses: what its launch line gives
/// the game, a custom launch option replacing the profile's own value, the last one winning. Every
/// part of the app that has to find the running server, or its cluster or mods, goes by this, so none
/// can reach a different one than the start checked.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Effective {
    /// The game port (UDP). An ASA server binds only this one, not the one above it.
    pub port: u16,
    pub rcon_port: u16,
    pub rcon_enabled: bool,
    /// The -MultiHome address, blank for every address.
    pub multihome: String,
    pub udp_port: Option<u16>,
    /// The -clusterID, blank for none.
    pub cluster_id: String,
    /// The -ClusterDirOverride, blank when the game uses its own `Saved` folder.
    pub cluster_dir: String,
    /// Every mod the line names in -mods= or -passivemods=.
    pub mods: Vec<u64>,
    /// Worked out from the settings, as a run found running had no readable command line and no
    /// recorded one: it may not be what the run really uses.
    pub guessed: bool,
}

/// The file name a server's launch record has, for the server with this id. None for no id.
pub fn launch_record_name(id: &str) -> Option<String> {
    let id: String = id.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')).collect();
    (!id.is_empty()).then(|| format!("ServerHubLaunch-{id}.txt"))
}

/// Where the line a server was last started with is kept, so a run found again after this app
/// restarts is known by it even when Windows won't show its command line. Named by the server's id,
/// as servers sharing one install share its Saved folder. None for a server with no id.
pub fn launch_record(s: &Server) -> Option<PathBuf> {
    let save_games = s.save_games_dir();
    launch_record_name(&s.endpoint).map(|name| save_games.parent().unwrap_or(&save_games).join(name))
}

pub(crate) const PASSWORD_ARGUMENT_WARNING: &str =
    "Remove password arguments from Extra arguments and set the admin and join passwords on Overview before starting.";

pub(crate) fn has_password_option(line: &str) -> bool {
    line.split_whitespace().flat_map(|word| word.split('?')).any(|part| {
        let name = part.split('=').next().unwrap_or_default();
        name.replace(['"', '\''], "").to_ascii_lowercase().contains("password")
    })
}

/// Cluster IDs name a single subfolder under `<cluster_dir>/clusters/`.
/// Allow only 1..=64 ASCII letters, digits, underscores, or hyphens so an ID can never
/// traverse out of `clusters/` or inject launch options.
pub(crate) fn valid_cluster_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Active event codes (`-ActiveEvent=<code>`) must be a single safe identifier token.
pub(crate) fn valid_event_code(code: &str) -> bool {
    !code.is_empty() && code.len() <= 64 && code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Server platform identifiers allowed in `-ServerPlatform=`.
pub(crate) fn valid_platform(platform: &str) -> bool {
    matches!(platform, "PC" | "PS5" | "XSX" | "WINGDK" | "ALL")
}

/// Splits `text` on `?` outside double quotes so a `?` inside a quoted password stays intact.
fn split_unquoted_q(text: &str) -> Vec<&str> {
    let mut quoted = false;
    text.split(|c| {
        if c == '"' {
            quoted = !quoted;
        }
        c == '?' && !quoted
    })
    .collect()
}

/// Safe, non-secret ARK URL options that may follow a URL-valued parameter inside a map launch token.
fn is_safe_ark_url_option(part: &str) -> bool {
    let key = part
        .split(['=', ' ', '\t', ':'])
        .next()
        .unwrap_or_default()
        .trim_matches('"')
        .to_ascii_lowercase();
    matches!(
        key.as_str(),
        "altsavedirectoryname"
            | "port"
            | "queryport"
            | "rconport"
            | "rconenabled"
            | "multihome"
            | "listen"
            | "brawsockets"
            | "maxplayers"
            | "servergamelog"
            | "eventcolorschanceoverride"
            | "preventdownloadsurvivors"
            | "preventdownloaditems"
            | "preventdownloaddinos"
            | "preventuploadsurvivors"
            | "preventuploaditems"
            | "preventuploaddinos"
    )
}

/// Keep unrelated URL options (particularly the save folder) even when a credential
/// shares their token. A '?' inside a quoted password is part of its value.
fn scrub_argument(arg: &str, keep_keys: bool) -> String {
    let wrapped = arg.starts_with('"') && arg.ends_with('"') && arg.len() >= 2;
    let inner = if wrapped { &arg[1..arg.len() - 1] } else { arg };
    let mut parts = Vec::new();
    let mut in_url_query = false;
    for part in split_unquoted_q(inner) {
        if in_url_query {
            if is_safe_ark_url_option(part) && !has_password_option(part) && !private_launch_option(part) {
                in_url_query = false;
                parts.push(part.to_string());
            }
            continue;
        }
        if has_password_option(part) || (keep_keys && private_launch_option(part)) {
            let key = part.split(['=', ' ', '\t', ':']).next().unwrap_or_default();
            if keep_keys {
                if let Some((lhs, _)) = part.split_once('=') {
                    if !lhs.is_empty() && !lhs.contains("://") {
                        parts.push(format!("{lhs}="));
                    }
                } else if has_password_option(key) || private_launch_option(key) {
                    parts.push(format!("{key}="));
                }
                if part.contains("://") {
                    // Anything immediately following `://...?` can be the URL's query string (e.g. a signing token)
                    // until a known ARK URL option begins.
                    in_url_query = true;
                }
            }
        } else {
            parts.push(part.to_string());
        }
    }
    let out = parts.join("?");
    if wrapped && !out.is_empty() && out.chars().any(char::is_whitespace) {
        format!("\"{out}\"")
    } else {
        out
    }
}

/// Clean legacy profiles before showing, exporting or launching them.
pub(crate) fn clean_extra_args(line: &str) -> String {
    if !has_password_option(line) {
        return line.to_owned();
    }
    let mut skipping = false;
    let mut kept = Vec::new();
    for arg in split_args(line) {
        if has_password_option(&arg) {
            if arg.trim_start_matches('"').starts_with('?') {
                let clean = scrub_argument(&arg, false);
                if !clean.is_empty() && !clean.contains(char::is_whitespace) {
                    kept.push(clean);
                }
            }
            skipping = true;
        } else if !skipping || custom_arg(&arg).is_some() {
            skipping = false;
            kept.push(arg);
        }
    }
    kept.join(" ")
}

/// Keep a value-free marker on disk until the operator reviews an unsafe legacy
/// profile. Silently discarding a join password could open a private server.
pub(crate) fn saved_extra_args<S: serde::Serializer>(line: &str, serializer: S) -> Result<S::Ok, S::Error> {
    if has_password_option(line) {
        serializer.serialize_str(format!("{} ?ServerPassword=", clean_extra_args(line)).trim_start())
    } else {
        serializer.serialize_str(line)
    }
}

// Only for display and launch history. Keep the actual arguments passed to the game intact.
fn private_launch_option(part: &str) -> bool {
    let key = part
        .split(['=', ' ', '\t', ':'])
        .next()
        .unwrap_or_default()
        .replace(['"', '\'', '-', '_'], "")
        .to_ascii_lowercase();
    ["token", "secret", "apikey", "webhook", "adminlisturl", "authorization", "accesskey"]
        .iter()
        .any(|name| key.contains(name))
        || matches!(key.as_str(), "sig" | "signature" | "key" | "bearer")
        || part.contains("://")
}

/// Omit credential values while retaining the map, save folder and other process identifiers.
pub fn without_secrets(line: &str) -> String {
    let mut skipping = false;
    let mut shown = Vec::new();
    for arg in split_args(line) {
        let inner = arg.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')).unwrap_or(&arg);
        if has_password_option(&arg) || split_unquoted_q(inner).into_iter().any(private_launch_option) {
            skipping = true;
            let clean = scrub_argument(&arg, true);
            if !clean.is_empty() {
                shown.push(clean);
            }
        } else if !skipping || custom_arg(&arg).is_some() {
            skipping = false;
            shown.push(arg);
        }
    }
    shown.join(" ")
}

/// Keeps the line a run was just started with, for the process `run` names (its id and creation
/// time), with passwords left out and the rest sealed for this profile.
#[cfg(test)]
pub fn record_launch(s: &Server, run: (u32, u64), line: &str) -> std::io::Result<()> {
    record_launch_mode(s, run, line, crate::engine::ApiMode::configured(s))
}

pub(crate) fn record_launch_mode(s: &Server, run: (u32, u64), line: &str, mode: crate::engine::ApiMode) -> std::io::Result<()> {
    let Some(path) = launch_record(s) else { return Ok(()) };
    if !s.folder.trim().is_empty() {
        let root = Path::new(&s.folder);
        crate::paths::ensure_inside(&path, root)?;
        crate::paths::reject_reparse_beneath(&path, root)?;
    }
    // A sealed record we can't decrypt stays available for recovery.
    if let Err(error) = read_launch_record(&path, &s.endpoint) {
        if error.kind() == std::io::ErrorKind::Unsupported {
            return Err(error);
        }
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let record = serde_json::json!({ "pid": run.0, "created": run.1, "line": without_secrets(line), "apiMode": mode }).to_string();
    let sealed = crate::secure::seal_at(Some(&s.endpoint), "launch_record", &record)
        .ok_or_else(|| std::io::Error::other("the launch line couldn't be encrypted"))?;
    crate::config::atomic_write(&path, sealed.as_bytes())
}

/// The recorded launch line, only if it was recorded for this very process (`run`: its id and
/// creation time), so an older run's line never stands in for one started some other way.
#[cfg(test)]
pub fn recorded_launch(s: &Server, run: Option<(u32, u64)>) -> Option<String> {
    let (identity, line, _) = launch_record_contents(s)?;
    (Some(identity) == run).then_some(line)
}

/// Read the identity before matching any candidate, including one whose command line is unreadable.
pub(crate) fn launch_record_contents(s: &Server) -> Option<((u32, u64), String, crate::engine::ApiMode)> {
    let path = launch_record(s)?;
    let plain = match read_launch_record(&path, &s.endpoint) {
        Ok(plain) => plain,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            crate::engine::write_app_log("app", &format!("The saved launch record was kept: {error}"));
            return None;
        }
    };
    let Some(record) = plain.and_then(|plain| serde_json::from_str::<serde_json::Value>(&plain).ok()) else {
        // Old plaintext and damaged records cannot describe a run.
        let _ = std::fs::remove_file(&path);
        return None;
    };
    let pid = u32::try_from(record["pid"].as_u64()?).ok()?;
    let created = record["created"].as_u64()?;
    let line = record["line"].as_str()?.trim();
    let mode = serde_json::from_value(record["apiMode"].clone()).unwrap_or_default();
    (!line.is_empty()).then(|| ((pid, created), line.to_string(), mode))
}

/// Unreadable envelopes block replacement. Damaged data without a recognized envelope can be replaced.
fn read_launch_record(path: &std::path::Path, endpoint: &str) -> std::io::Result<Option<String>> {
    use std::io::{Error, ErrorKind, Read};

    const MAX_BYTES: usize = 256 << 10;
    let file = crate::ini::open_regular(path)?;
    let mut text = String::new();
    file.take((MAX_BYTES + 1) as u64).read_to_string(&mut text)?;
    let too_long = text.len() > MAX_BYTES;
    let text = text.trim();
    let linux = if too_long {
        crate::secure::starts_linux_sealed(text)
    } else {
        crate::secure::is_linux_sealed(text)
    };
    #[cfg(not(target_os = "linux"))]
    if linux {
        return Err(Error::new(ErrorKind::Unsupported, "the launch record was saved on another system"));
    }
    let unreadable = || Error::new(ErrorKind::Unsupported, "the launch record couldn't be decrypted");
    if too_long {
        // There may be more of a sealed record beyond the read limit.
        let dpapi_header = text
            .get(..crate::secure::DPAPI_HEADER.len())
            .is_some_and(crate::secure::is_dpapi_sealed);
        return Err(if dpapi_header || linux {
            unreadable()
        } else {
            Error::other("the launch record exceeds the size limit")
        });
    }
    let opened = crate::secure::unseal_at(Some(endpoint), "launch_record", text);
    if opened.is_none() && crate::secure::is_sealed(text) {
        return Err(unreadable());
    }
    Ok(opened)
}

impl Effective {
    /// The address this app reaches the console on: the server's own address, or this PC when it listens on every one.
    pub fn rcon_host(&self) -> &str {
        if self.multihome.is_empty() {
            "127.0.0.1"
        } else {
            &self.multihome
        }
    }
}

/// What `s` is launched with now.
pub fn effective(s: &Server) -> Effective {
    effective_line(&arguments(s), s)
}

/// What a whole launch line gives the game, such as the one a run was started or found with. A line
/// that doesn't name the game, console port or console switch leaves those as `s` has them, as the
/// game then reads them from the settings file this app writes; one that names no address, data
/// port, cluster or mod has none.
pub fn effective_line(line: &str, s: &Server) -> Effective {
    let mut found = Effective {
        port: s.port,
        rcon_port: s.rcon_port,
        rcon_enabled: s.rcon_enabled,
        ..Effective::default()
    };
    let value = |text: &str| text.trim().trim_matches('"').trim().to_string();
    let args = split_args(line);
    found.mods = applied_mods(&args).0;
    for arg in args {
        // A map option starts with ?, and they come chained in one piece after the map, such as
        // TheIsland_WP?Port=7777?RCONPort=28000. A flag can hold a ? in its value and stays whole.
        let options: Vec<&str> = if arg.starts_with('-') {
            vec![&arg[..]]
        } else if arg.contains('?') {
            arg.split('?').skip(1).filter(|part| !part.is_empty()).collect()
        } else {
            Vec::new()
        };
        for option in options {
            let (key, text) = option.split_once('=').unwrap_or((option, ""));
            let flag = arg.starts_with('-');
            let key = key.trim_start_matches('-').to_ascii_lowercase();
            let text = value(text);
            match key.as_str() {
                // Ports and the console switch can be map options or launch flags.
                // A bare -RCONEnabled is on.
                "rconenabled" if flag && text.is_empty() => found.rcon_enabled = true,
                "rconenabled" => found.rcon_enabled = text.to_lowercase().parse().unwrap_or(found.rcon_enabled),
                "port" => found.port = text.parse().unwrap_or(found.port),
                "rconport" => found.rcon_port = text.parse().unwrap_or(found.rcon_port),
                "udpsocketport" if flag => found.udp_port = text.parse().ok().or(found.udp_port),
                "multihome" if flag => found.multihome = text,
                "clusterid" if flag => found.cluster_id = text,
                "clusterdiroverride" if flag => found.cluster_dir = folder_value(&text),
                _ => {}
            }
        }
    }
    // 0.0.0.0 is every address, as a blank one is.
    if found.multihome == "0.0.0.0" {
        found.multihome.clear();
    }
    found
}

/// How often the game started with `line` saves by itself: as its settings file or that line says, the shorter if both do,
/// or its own 15 minutes. None when it can't be told, or is no time at all.
pub(crate) fn autosave_period(line: &str, s: &Server) -> Option<std::time::Duration> {
    const KEY: &str = "AutoSavePeriodMinutes";
    let text = crate::ini::read_existing(&s.ini_dir().join("GameUserSettings.ini")).ok()?;
    let on_line = line
        .split(['?', ' ', '"'])
        .filter_map(|option| option.split_once('='))
        .filter(|(key, _)| key.eq_ignore_ascii_case(KEY))
        .map(|(_, minutes)| minutes.to_string());
    let minutes = on_line
        .chain(crate::ini::get(&text, "ServerSettings", KEY))
        .map(|minutes| minutes.trim().parse().unwrap_or(0.0))
        .reduce(f64::min)
        .unwrap_or(15.0);
    std::time::Duration::try_from_secs_f64(minutes * 60.0)
        .ok()
        .filter(|every| !every.is_zero())
}

/// A folder from the launch line without a closing backslash, which would escape the quote after
/// it. A drive's root keeps its own, as D: alone means the current folder on that drive.
/// A blank one stays blank: no folder set, not the drive's root.
fn folder_value(dir: &str) -> String {
    let dir = dir.trim().trim_matches('"').trim();
    let trimmed = dir.trim_end_matches('\\');
    if dir.is_empty() {
        String::new()
    } else if trimmed.is_empty() || trimmed.ends_with(':') {
        format!("{trimmed}\\")
    } else {
        trimmed.to_string()
    }
}

/// Custom launch options without the ones that set a port, for a copy of a server: it gets ports of
/// its own, which an inherited option would replace at launch. These are exactly the port options
/// `effective_line` reads: ?Port, ?RCONPort, -port, -RCONPort and -UDPSocketPort.
pub fn without_port_options(extra_args: &str) -> String {
    without_options(extra_args, &["port", "rconport"], &["-port", "-rconport", "-udpsocketport"])
}

pub(crate) fn with_world_options(current: &str, incoming: &str) -> String {
    let mut args = without_options(current, &["altsavedirectoryname"], &["-clusterid", "-clusterdiroverride"]);
    if let Some(folder) = alt_save_folder(incoming) {
        if !args.is_empty() {
            args.push(' ');
        }
        args.push_str(&format!("?AltSaveDirectoryName={folder}"));
    }
    args
}

fn without_options(extra_args: &str, url: &[&str], flags: &[&str]) -> String {
    let key_of = |part: &str| option_key(part).to_ascii_lowercase();
    let kept = split_args(extra_args).into_iter().filter_map(|arg| {
        // Quoted as a whole it counts as well. One that isn't used stays as it was typed.
        let arg = custom_arg(&arg).unwrap_or(arg);
        if let Some(rest) = arg.strip_prefix('?') {
            let parts: Vec<&str> = rest
                .split('?')
                .filter(|part| !part.is_empty() && !url.contains(&key_of(part).as_str()))
                .collect();
            (!parts.is_empty()).then(|| format!("?{}", parts.join("?")))
        } else {
            (!flags.contains(&key_of(&arg).as_str())).then_some(arg)
        }
    });
    kept.collect::<Vec<_>>().join(" ")
}

/// The cluster a server is launched in (blank for none) and the folder that holds the game's
/// `clusters` folder for it, as its launch line has them: the -ClusterDirOverride, or the game's own
/// `Saved` folder when a custom -clusterID names no folder. Backups and restores of cluster data go by
/// this, so they reach the cluster the server really uses.
pub fn cluster_place(s: &Server) -> (String, PathBuf) {
    cluster_place_of(effective(s), s)
}

/// As `cluster_place`, for what a run was `launched` with.
pub fn cluster_place_of(launched: Effective, s: &Server) -> (String, PathBuf) {
    let cluster_id = if valid_cluster_id(&launched.cluster_id) {
        launched.cluster_id
    } else {
        String::new()
    };
    let base = if !launched.cluster_dir.is_empty() {
        PathBuf::from(&launched.cluster_dir)
    } else if cluster_id.is_empty() {
        PathBuf::from(s.cluster_folder())
    } else {
        let save_games = s.save_games_dir();
        save_games.parent().map_or(save_games.clone(), Path::to_path_buf)
    };
    (cluster_id, base)
}

/// The flags of the one-time switches that are on.
pub(crate) fn armed_one_shots(s: &Server) -> Vec<String> {
    let flags = [
        (s.wipe_tinker_exploit, "-ForceWipeTinkerExploit"),
        (s.wipe_tinker_exploit_no_dinos, "-ForceWipeTinkerExploitNoDinos"),
        (s.clear_item_traits, "-ForceClearItemTraits"),
    ];
    flags.into_iter().filter(|(on, _)| *on).map(|(_, flag)| flag.to_string()).collect()
}

/// Clears the switches that apply to one start only and are on `line`, the line a run was started
/// with, and takes them off it, so the run isn't said to need a restart for having lost them. Says
/// what ran. One the custom launch options pass as well stays on the line, as it will be passed again.
pub(crate) fn clear_one_shots(s: &mut Server, line: &mut String) -> Vec<&'static str> {
    let on_line = |line: &str, flag: &str| line.split(' ').any(|part| part.eq_ignore_ascii_case(flag));
    let mut ran = Vec::new();
    for (on, flag, label) in [
        (
            &mut s.wipe_tinker_exploit,
            "-ForceWipeTinkerExploit",
            "Wipe items and creatures made with the tinker exploit",
        ),
        (
            &mut s.wipe_tinker_exploit_no_dinos,
            "-ForceWipeTinkerExploitNoDinos",
            "Wipe tinker exploit items only",
        ),
        (&mut s.clear_item_traits, "-ForceClearItemTraits", "Clear all item traits"),
    ] {
        if on_line(line, flag) && std::mem::take(on) {
            ran.push(label);
        }
    }
    let next = arguments(s);
    for flag in ["-ForceWipeTinkerExploit", "-ForceWipeTinkerExploitNoDinos", "-ForceClearItemTraits"] {
        if !on_line(&next, flag) && on_line(line, flag) {
            *line = line
                .split(' ')
                .filter(|part| !part.eq_ignore_ascii_case(flag))
                .collect::<Vec<_>>()
                .join(" ");
        }
    }
    ran
}

/// Gives a copy of a server ports of its own, so the two never clash: free game, console and data
/// ports (a data port only when the original has one, however it was set), and none of the
/// original's port options left in the launch options, where they would replace those at launch.
/// `busy` holds the ports running servers were started on, as (is TCP, port), which an edit since can't free.
/// The one-time switches are off in the copy.
pub fn give_copy_ports(config: &crate::config::Config, copy: &mut Server, busy: &[(bool, u16)]) {
    let with_udp = effective(copy).udp_port.is_some();
    // A one-time wipe armed on the original isn't meant for its copy's world.
    (copy.wipe_tinker_exploit, copy.wipe_tinker_exploit_no_dinos, copy.clear_item_traits) = (false, false, false);
    copy.extra_args = without_port_options(&copy.extra_args);
    (copy.port, copy.rcon_port, copy.udp_port) = config.copy_ports_besides(with_udp, busy);
}

/// A launch line for showing, with `hidden` (the public address, while the app hides it) masked
/// wherever it stands whole, such as in -MultiHome=. What the server is started with is unchanged.
pub fn shown_line(line: &str, hidden: Option<&str>) -> String {
    if has_password_option(line) {
        return PASSWORD_ARGUMENT_WARNING.to_string();
    }
    let Some(ip) = hidden.map(str::trim).filter(|ip| !ip.is_empty()) else {
        return line.to_string();
    };
    // A : after an IPv4 address starts its port, as in 203.0.113.9:7777; in IPv6 it's part of the address.
    let v6 = ip.contains(':');
    let part_of_address = |c: char| c.is_ascii_alphanumeric() || c == '.' || (v6 && c == ':');
    let mut shown = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(at) = rest.find(ip) {
        let (before, after) = (&rest[..at], &rest[at + ip.len()..]);
        let whole = !before.ends_with(part_of_address) && !after.starts_with(part_of_address);
        shown.push_str(before);
        shown.push_str(&if whole { crate::net::shown_ip(ip, true) } else { ip.to_string() });
        rest = after;
    }
    shown.push_str(rest);
    shown
}

pub fn arguments(s: &Server) -> String {
    arguments_on(s, chrono::Local::now().date_naive())
}

fn arguments_on(s: &Server, today: chrono::NaiveDate) -> String {
    let start = if s.omit_start { "" } else { "start " };
    let mut url = vec![
        format!("{start}{}", s.map.trim()),
        format!("?Port={}", s.port),
        format!("?RCONEnabled={}", if s.rcon_enabled { "True" } else { "False" }),
    ];
    if let Some(chance) = s.event_colour_chance {
        url.push(format!("?EventColorsChanceOverride={chance}"));
    }
    let mut flags: Vec<String> = Vec::new();
    let address = s.multihome_ip.trim();
    if !address.is_empty() {
        flags.push(format!("-MultiHome={}", quoted(address)));
    }
    if let Some(port) = s.udp_port {
        flags.push(format!("-UDPSocketPort={port}"));
    }
    flags.push("-servergamelog".into());
    if !s.battleye {
        flags.push("-NoBattlEye".into());
    }
    let running = events::running(s, today);
    let event = if s.schedule_events {
        running.iter().find(|e| !e.is_mod).map_or("", |e| e.code.as_str())
    } else {
        s.active_event.as_str()
    }
    .trim();
    if valid_event_code(event) {
        flags.push(format!("-ActiveEvent={event}"));
    }
    if s.auto_managed_mods {
        flags.push("-automanagedmods".into());
    }
    push_mods(s, running.iter().filter_map(|e| e.mod_id()), &mut flags);
    flags.push(format!("-WinLiveMaxPlayers={}", s.max_players));
    let platforms: Vec<&str> = s
        .platforms
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|platform| valid_platform(platform))
        .collect();
    flags.push(format!("-ServerPlatform={}", platforms.join("+")));
    if s.force_respawn_dinos {
        flags.push("-ForceRespawnDinos".into());
    }
    let cluster_id = s.cluster_id.trim();
    if valid_cluster_id(cluster_id) {
        flags.push(format!("-clusterID={}", quoted(cluster_id)));
        let dir = s.cluster_folder();
        // A backslash before the closing quote would escape it. A drive's root keeps its own, and
        // having no space, it's never quoted.
        // With no folder at all, the game keeps the cluster in its own, rather than a blank override.
        let dir = folder_value(&dir);
        if !dir.is_empty() {
            flags.push(format!("-ClusterDirOverride={}", quoted(&dir)));
        }
    }
    if s.exclusive_join {
        flags.push("-exclusivejoin".into());
    }
    if s.no_wild_babies {
        flags.push("-NoWildBabies".into());
    }
    if s.no_game_analytics {
        flags.push("-NoGameAnalytics".into());
    }
    for (on, flag) in [
        (s.no_hang_detection, "-NoHangDetection"),
        (s.no_anti_speed_hack, "-noantispeedhack"),
        (s.clamp_item_quality, "-ForceClampItemQuality"),
        (s.wipe_tinker_exploit, "-ForceWipeTinkerExploit"),
        (s.wipe_tinker_exploit_no_dinos, "-ForceWipeTinkerExploitNoDinos"),
        (s.clear_item_traits, "-ForceClearItemTraits"),
    ] {
        if on {
            flags.push(flag.into());
        }
    }
    if s.dynamic_enabled {
        flags.push("-UseDynamicConfig".into());
    }
    merge_custom(&s.extra_args, &mut url, &mut flags);
    format!("{} {}", url.concat(), flags.join(" "))
}

/// What an option is named, ahead of its `=`.
fn option_key(option: &str) -> &str {
    option.split('=').next().unwrap_or(option)
}

/// Adds the mods the server runs: its own, its map's, and those of the `events` running now.
fn push_mods(s: &Server, events: impl Iterator<Item = u64>, flags: &mut Vec<String>) {
    let mut mods: Vec<u64> = s.mods.iter().copied().filter(|m| !s.disabled_mods.contains(m)).collect();
    if let Some(id) = s.map_mod.filter(|id| s.custom_map && !mods.contains(id)) {
        mods.insert(0, id);
    }
    if s.map.trim().eq_ignore_ascii_case(CLUB_ARK_MAP) && !mods.contains(&CLUB_ARK_MOD) {
        mods.push(CLUB_ARK_MOD);
    }
    if s.broadcast_mod && !mods.contains(&s.broadcast_mod_id) {
        mods.push(s.broadcast_mod_id);
    }
    let manual = (!s.schedule_events).then_some(s.manual_event_mod).flatten();
    for id in events.chain(manual) {
        if !mods.contains(&id) {
            mods.push(id);
        }
    }
    mods.sort_by_key(|id| !s.passive_mods.contains(id));
    if !mods.is_empty() {
        let suffix = |id: &u64| if s.dev_mods.contains(id) { "-dev" } else { "" };
        let ids: Vec<String> = mods.iter().map(|id| format!("{id}{}", suffix(id))).collect();
        flags.push(format!("-mods={}", ids.join(",")));
    }
    // Passive mods stay in -mods, listed first, and are named again here.
    let passive: Vec<String> = mods.iter().filter(|id| s.passive_mods.contains(id)).map(u64::to_string).collect();
    if !passive.is_empty() {
        flags.push(format!("-passivemods={}", passive.join(",")));
    }
}

/// Custom arguments replace a matching option, otherwise they are appended.
fn merge_custom(extra_args: &str, url: &mut Vec<String>, flags: &mut Vec<String>) {
    let same = |a: &str, key: &str| option_key(a).eq_ignore_ascii_case(key);
    let cleaned;
    let extra_args = if has_password_option(extra_args) {
        cleaned = clean_extra_args(extra_args);
        cleaned.as_str()
    } else {
        extra_args
    };
    for extra in custom_args(extra_args) {
        let extra = extra.as_str();
        let key = option_key(extra);
        if key.eq_ignore_ascii_case("-usedynamicconfig") {
            continue;
        }
        // A map option starts with ?. A flag can hold a ? in its value and still be a flag.
        let list = if extra.starts_with('?') { &mut *url } else { &mut *flags };
        match list.iter().position(|f| same(f, key)) {
            Some(i) => list[i] = extra.to_string(),
            None => list.push(extra.to_string()),
        }
    }
}

/// What a new server's settings file starts with. Its console port and passwords are added on top.
const NEW_SERVER_SETTINGS: &str = "[ServerSettings]\n\
    ShowMapPlayerLocation=True\n\
    AllowThirdPersonPlayer=True\n\
    ServerPVE=False\n\
    ServerCrosshair=True\n\
    TheMaxStructuresInRange=10500\n\
    StartTimeHour=-1\n\
    OxygenSwimSpeedStatMultiplier=1\n\
    StructurePreventResourceRadiusMultiplier=1\n\
    TribeNameChangeCooldown=15\n\
    PlatformSaddleBuildAreaBoundsMultiplier=1\n\
    AlwaysAllowStructurePickup=True\n\
    StructurePickupTimeAfterPlacement=30\n\
    StructurePickupHoldDuration=0.5\n\
    AllowHideDamageSourceFromLogs=True\n\
    RaidDinoCharacterFoodDrainMultiplier=1\n\
    PvEDinoDecayPeriodMultiplier=1\n\
    KickIdlePlayersPeriod=3600\n\
    PerPlatformMaxStructuresMultiplier=1\n\
    AutoSavePeriodMinutes=15\n\
    MaxTamedDinos=5000\n\
    MaxTamedDinos_SoftTameLimit=5000\n\
    MaxTamedDinos_SoftTameLimit_CountdownForDeletionDuration=604800\n\
    OverrideSecondsUntilBuriedTreasureAutoReveals=1209600\n\
    ItemStackSizeMultiplier=1\n\
    RCONServerGameLogBuffer=600\n\
    ImplantSuicideCD=28800\n\
    AllowHitMarkers=True\n\
    ForceGachaUnhappyInCaves=True\n";

/// The address the game is given for a managed server's admin list, and what is recorded as written.
pub fn admin_list_url(s: &Server, index: usize, port: u16) -> String {
    format!("http://127.0.0.1:{port}/adminlist/{}.txt", s.local_name(index))
}

/// Settings the game reads from GameUserSettings.ini rather than the command line.
pub fn ini_values(s: &Server, index: usize, port: u16) -> Vec<(&'static str, &'static str, String)> {
    let name = s.local_name(index);
    let mut values = vec![
        ("SessionSettings", "SessionName", s.session_name.clone()),
        (
            "ServerSettings",
            "RCONEnabled",
            if s.rcon_enabled { "True" } else { "False" }.to_string(),
        ),
        ("ServerSettings", "RCONPort", s.rcon_port.to_string()),
        ("ServerSettings", "ServerAdminPassword", s.rcon_password.clone()),
        ("ServerSettings", "ServerPassword", s.server_password.clone()),
        // An ini value is one line, so line breaks are written the way the game reads them.
        ("MessageOfTheDay", "Message", s.motd.replace("\r\n", "\n").replace('\n', "\\n")),
        ("MessageOfTheDay", "Duration", s.motd_seconds.to_string()),
    ];
    if s.dynamic_enabled {
        let url = format!("\"http://127.0.0.1:{port}/dynamicconfig/{name}.ini\"");
        values.push(("ServerSettings", "CustomDynamicConfigUrl", url));
        if has_live_tuning(s) {
            let url = format!("\"http://127.0.0.1:{port}/livetuning/{name}.json\"");
            values.push(("ServerSettings", "CustomLiveTuningUrl", url));
        }
    }
    if s.manage_admins {
        values.push(("ServerSettings", "AdminListURL", format!("\"{}\"", admin_list_url(s, index, port))));
        values.push(("ServerSettings", "UpdateAllowedCheatersInterval", ADMIN_REFRESH_SECONDS.to_string()));
    }
    values
}

pub(crate) fn has_live_tuning(s: &Server) -> bool {
    !s.dynamic_tuning.trim().is_empty() || s.dynamic_profiles.iter().any(|p| !p.tuning.trim().is_empty())
}

/// Our local URL format only; preserve links to external services and unrelated local routes.
fn owned_live_url(url: &str, route: &str, extension: &str) -> bool {
    let Some((port, path)) = url
        .trim()
        .trim_matches('"')
        .strip_prefix("http://127.0.0.1:")
        .and_then(|tail| tail.split_once('/'))
    else {
        return false;
    };
    port.parse::<u16>().is_ok_and(|port| port != 0)
        && path
            .strip_prefix(route)
            .and_then(|tail| tail.strip_prefix('/'))
            .and_then(|name| name.strip_suffix(extension))
            .is_some_and(|name| !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)))
}

const LIVE_LINKS: [(&str, &str, &str); 2] = [
    ("CustomDynamicConfigUrl", "dynamicconfig", ".ini"),
    ("CustomLiveTuningUrl", "livetuning", ".json"),
];

pub(crate) fn has_own_live_urls(text: &str) -> bool {
    LIVE_LINKS.iter().any(|(key, route, extension)| {
        crate::ini::get(text, "ServerSettings", key).is_some_and(|url| owned_live_url(&url, route, extension))
    })
}

fn remove_unused_live_urls(mut text: String, s: &Server) -> String {
    for ((key, route, extension), used) in LIVE_LINKS
        .into_iter()
        .zip([s.dynamic_enabled, s.dynamic_enabled && has_live_tuning(s)])
    {
        if !used {
            // Include duplicate assignments, but retain any independent value of the same key.
            text = crate::ini::remove_matching_values(&text, "ServerSettings", key, |value| owned_live_url(value, route, extension)).0;
        }
    }
    text
}

/// `text` with the settings this app writes into GameUserSettings.ini at each start, such as the
/// server's own name, ports and passwords.
pub fn with_own_values(text: String, s: &Server, index: usize, port: u16) -> String {
    let text = ini_values(s, index, port)
        .into_iter()
        .fold(remove_unused_live_urls(text, s), |text, (section, key, value)| {
            // `set` replaces only the last line, so a repeated one, such as another server's password, goes first.
            let text = if crate::ini::count_key(&text, section, key) > 1 {
                crate::ini::remove_key(&text, section, key).0
            } else {
                text
            };
            crate::ini::set(&text, section, key, &value)
        });
    // The admin address this app wrote only stays while this server is managed, or it would keep serving admin
    // rights. Only the exact address recorded when it was written goes; any other, whatever its port or form, is
    // someone else's and is left alone.
    let own_link = crate::ini::get(&text, "ServerSettings", "AdminListURL").is_some_and(|link| owned_admin_link(&link, s));
    if !s.manage_admins && own_link {
        return crate::ini::remove_key(&text, "ServerSettings", "AdminListURL").0;
    }
    text
}

/// A copied GameUserSettings.ini with the admin list the way the destination has it. The address belongs to
/// the destination, so the source's never carries over: a managed destination gets its own, and an unmanaged one
/// keeps the address already in its file, or none.
pub fn with_destination_admin_list(copied: String, destination_before: &str, s: &Server) -> String {
    if s.manage_admins {
        return copied;
    }
    let copied = crate::ini::remove_key(&copied, "ServerSettings", "AdminListURL").0;
    match crate::ini::get(destination_before, "ServerSettings", "AdminListURL")
        .filter(|link| !link.trim().trim_matches('"').is_empty() && !owned_admin_link(link, s))
    {
        Some(link) => crate::ini::set(&copied, "ServerSettings", "AdminListURL", &link),
        None => copied,
    }
}

/// Settings brought in from a file with no admin list address this app made for another server, which would
/// give that server's admins rights on this one. An address from anywhere else comes along.
pub fn without_foreign_admin_list(incoming: String, destination_before: &str, s: &Server) -> String {
    let made_here = crate::ini::get(&incoming, "ServerSettings", "AdminListURL").is_some_and(|link| admin_link_port(&link).is_some());
    if !made_here {
        return incoming;
    }
    let cleared = crate::ini::remove_key(&incoming, "ServerSettings", "AdminListURL").0;
    with_destination_admin_list(cleared, destination_before, s)
}

/// The GameUserSettings.ini text a copy writes for `s`, from the source's `text` and what the destination's file
/// held before. The source's name, ports, passwords and admin address never reach it. An empty source stays
/// empty, so the destination's next start fills in a new server's settings, unless the destination keeps an
/// admin list or spectator password of its own, which go with those new-server settings.
pub fn copied_game_user_settings(text: String, destination_before: &str, s: &Server, index: usize, port: u16) -> String {
    let spectator = crate::ini::get(destination_before, "ServerSettings", "SpectatorPassword");
    let copied = if text.trim().is_empty() {
        if spectator.is_none() && with_destination_admin_list(String::new(), destination_before, s).trim().is_empty() {
            return text;
        }
        NEW_SERVER_SETTINGS.to_string()
    } else {
        with_own_values(text, s, index, port)
    };
    let copied = with_destination_admin_list(copied, destination_before, s);
    let copied = crate::ini::remove_key(&copied, "ServerSettings", "SpectatorPassword").0;
    match spectator {
        Some(password) => crate::ini::set(&copied, "ServerSettings", "SpectatorPassword", &password),
        None => copied,
    }
}

/// What a running server was really started with, from its whole command line. It stays in this
/// app's own wording when they match, so quoting alone never looks like a change to restart for.
pub fn adopted_line(real: &str, server: &Server) -> String {
    let rest = observed_arguments(real).unwrap_or("");
    let plain = |text: &str| split_args(text).join(" ").replace('"', "");
    let ours = arguments(server);
    if rest.is_empty() || plain(rest) == plain(&ours) {
        ours
    } else {
        rest.to_string()
    }
}

pub(crate) fn observed_arguments(real: &str) -> Option<&str> {
    let real = real.trim();
    // shortcut: an unquoted path with spaces reads as a changed line, only other launchers do that.
    let rest = match real.strip_prefix('"') {
        Some(quoted) => quoted.split_once('"').map_or("", |(_, rest)| rest),
        None => real.split_once(char::is_whitespace).map_or("", |(_, rest)| rest),
    };
    let rest = rest.trim();
    (!rest.is_empty()).then_some(rest)
}

/// Separate the actual map and its options, including a map token another launcher quotes as a whole.
pub(crate) fn file_options(line: &str) -> Option<(String, String)> {
    let mut args = split_args(line).into_iter().skip_while(|arg| arg.eq_ignore_ascii_case("start"));
    let first = args.next()?;
    let whole = first.strip_prefix('"').and_then(|arg| arg.strip_suffix('"'));
    let mut parts = whole.unwrap_or(&first).split('?');
    let map = parts.next()?;
    if map.starts_with('-') || !crate::config::single_folder(map) {
        return None;
    }
    let mut options = String::new();
    for part in parts {
        options.push('?');
        if let Some((key, value)) = part
            .split_once('=')
            .filter(|(_, value)| whole.is_some() && value.contains(char::is_whitespace))
        {
            options.push_str(&format!("{key}={}", quoted(value)));
        } else {
            options.push_str(part);
        }
    }
    for arg in args {
        options.push(' ');
        options.push_str(&arg);
    }
    Some((map.into(), options))
}

/// World filename from the applied launch, not the map or save-folder edited for a future start.
pub(crate) fn world_on_line(server: &Server, line: &str) -> Option<PathBuf> {
    let (map, extra_args) = file_options(line)?;
    let applied = Server {
        map,
        extra_args,
        ..server.clone()
    };
    applied.safe_map().then(|| applied.saves_dir().join(format!("{}.ark", applied.map)))
}

/// The port a server's settings file tells the game to ask this app on.
pub fn local_port(ini: &str) -> Option<u16> {
    let ours = |line: &&str| {
        ["/dynamicconfig/", "/livetuning/", "/adminlist/"]
            .iter()
            .any(|path| line.contains(path))
    };
    ini.lines().filter(ours).find_map(|line| {
        let (_, rest) = line.split_once("http://127.0.0.1:")?;
        rest.split(|c: char| !c.is_ascii_digit())
            .next()?
            .parse()
            .ok()
            .filter(|port| *port > 0)
    })
}

/// True when a server was started without live settings, so it won't ask for them until it restarts.
pub fn started_without_live_settings(line: &str) -> bool {
    !line.is_empty()
        && !split_args(line)
            .iter()
            .any(|arg| arg.trim_matches('"').eq_ignore_ascii_case("-UseDynamicConfig"))
}

/// Wraps a value in quotes when it holds whitespace.
fn quoted(value: &str) -> String {
    // A quote inside would end the value early and let the rest pass as more options.
    let value = value.replace('"', "");
    if value.chars().any(char::is_whitespace) {
        format!("\"{value}\"")
    } else {
        value
    }
}

/// What an `?AltSaveDirectoryName=` option makes of the save folder.
enum AltSave {
    Unset,
    Folder(String),
    Reserved(&'static str),
    Unknown,
}

/// The save folder of a server whose options name none.
pub(crate) const USUAL_SAVES: &str = "SavedArks";

/// The game's own folders in Saved, and where the app's restores are, so a world in one would be taken for its files.
pub(crate) const OWN_FOLDERS: [&str; 6] = [USUAL_SAVES, "SaveGames", "Config", "Logs", "Crashes", "clusters"];

/// What the custom options make of the save folder after they are merged onto the launch line.
/// Which of two different names, or a flag of that name, the game takes
/// isn't known. A blank one isn't the usual folder: the game then saves in Saved\TheIsland_WP (seen on a live server).
fn alt_save(extra_args: &str) -> AltSave {
    let named = |part: &str| {
        option_key(part)
            .trim_start_matches('-')
            .eq_ignore_ascii_case("AltSaveDirectoryName")
    };
    let (mut url, mut flags) = (Vec::new(), Vec::new());
    merge_custom(extra_args, &mut url, &mut flags);
    let mut values = url
        .iter()
        .flat_map(|option| option.split('?').skip(1))
        .filter(|part| named(part))
        .map(|part| part.split_once('=').map_or("", |(_, value)| value).trim_matches('"'));
    let value = values.next();
    let Some(value) =
        value.filter(|value| values.all(|other| other.eq_ignore_ascii_case(value)) && !flags.iter().any(|flag| flag.split('?').any(named)))
    else {
        return if value.is_none() && !flags.iter().any(|flag| flag.split('?').any(named)) {
            AltSave::Unset
        } else {
            AltSave::Unknown
        };
    };
    let parts: Vec<&str> = value.split(['/', '\\']).collect();
    // Windows drops a dot or space at the end, and a short name is another folder's.
    let usable =
        |part: &&str| crate::config::single_folder(part) && !part.ends_with(['.', ' ']) && !part.starts_with(' ') && !part.contains('~');
    if let Some(name) = OWN_FOLDERS
        .into_iter()
        .find(|name| name.eq_ignore_ascii_case(parts[0].trim_end_matches(['.', ' '])))
    {
        AltSave::Reserved(name)
    } else if parts.iter().all(usable) {
        AltSave::Folder(parts.join(std::path::MAIN_SEPARATOR_STR))
    } else {
        AltSave::Unknown
    }
}

/// The save folder a custom `?AltSaveDirectoryName=` option names, if it is a usable folder, or one below
/// another, in Saved.
pub fn alt_save_folder(extra_args: &str) -> Option<String> {
    match alt_save(extra_args) {
        AltSave::Folder(name) => Some(name),
        _ => None,
    }
}

/// The custom options with the world kept in `folder` of Saved. None when no option can name it, as one with a space.
pub(crate) fn with_save_folder(extra_args: &str, folder: &str) -> Option<String> {
    let mut args = without_options(extra_args, &["altsavedirectoryname"], &["-altsavedirectoryname"]);
    if folder != USUAL_SAVES {
        if !args.is_empty() {
            args.push(' ');
        }
        args.push_str(&format!("?AltSaveDirectoryName={folder}"));
    }
    // Read back as a launch would, so a name the line loses or cuts short is never taken for set.
    let kept = match alt_save(&args) {
        AltSave::Folder(name) => name == folder,
        AltSave::Unset => folder == USUAL_SAVES,
        AltSave::Reserved(_) | AltSave::Unknown => false,
    };
    // The game's own reading of the line ends an option at a #.
    (kept && !folder.contains('#')).then_some(args)
}

/// Whether that option names something this app can't follow.
pub(crate) fn alt_save_unusable(extra_args: &str) -> bool {
    matches!(alt_save(extra_args), AltSave::Unknown | AltSave::Reserved(_))
}

pub(crate) fn reserved_save_tree(extra_args: &str) -> Option<&'static str> {
    if let AltSave::Reserved(tree) = alt_save(extra_args) {
        Some(tree)
    } else {
        None
    }
}

/// The folder in SavedArks, or in a chosen backup folder, that backups went to before the world itself was followed,
/// when that option named one.
pub(crate) fn alt_backup_folder(extra_args: &str) -> Option<String> {
    alt_save_option(extra_args).filter(|name| crate::config::single_folder(name))
}

/// The last value of that option, whatever it is. `extra_args` can be a whole launch line, whose options are
/// chained after the map. What comes before a ? is never an option.
fn alt_save_option(extra_args: &str) -> Option<String> {
    const KEY: &str = "altsavedirectoryname=";
    let options = |arg: String| {
        // One quoted as a whole counts only as it goes on the line, but a whole line can have its map quoted.
        let arg = match arg.strip_prefix('"') {
            Some(inner) if inner.trim_start().starts_with(['?', '-']) => custom_arg(&arg).unwrap_or_default(),
            _ => arg,
        };
        arg.split('?').skip(1).map(str::to_string).collect::<Vec<_>>()
    };
    let mut found = split_args(extra_args).into_iter().flat_map(options).filter_map(|part| {
        let head = part.get(..KEY.len())?;
        head.eq_ignore_ascii_case(KEY)
            .then(|| part[KEY.len()..].trim_matches('"').to_string())
    });
    found.next_back()
}

/// A custom argument as it goes on the command line. One in quotes as a whole, the usual Windows way
/// with a space in a path, gets them around its value instead: the game takes a value as quoted only
/// when the quote comes straight after the = (adamrehn.com/articles/idiosyncratic-argument-parsing-behaviour-in-unreal-engine-4).
/// None for one the game has no place for: it starts with neither ? nor -, or it is a map option or a
/// flag's name with a space in it, which would cut the line short.
fn custom_arg(arg: &str) -> Option<String> {
    let whole = arg
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .filter(|inner| !inner.contains('"'));
    let inner = whole.map_or(arg, str::trim);
    if !inner.starts_with(['?', '-']) {
        return None;
    }
    if whole.is_none() || !inner.contains(char::is_whitespace) {
        return Some(inner.to_string());
    }
    // A closing backslash would escape the quote after it.
    let (key, value) = inner
        .split_once('=')
        .filter(|(key, _)| key.starts_with('-') && !key.contains(char::is_whitespace))?;
    Some(format!("{key}=\"{}\"", value.trim_end_matches('\\')))
}

/// The custom arguments as they go on the command line.
pub(crate) fn custom_args(extra_args: &str) -> Vec<String> {
    split_args(extra_args).iter().filter_map(|arg| custom_arg(arg)).collect()
}

/// The custom arguments that can't go on the command line, by name only: a value can be a password, and
/// so can the words after one typed with a space in it.
pub(crate) fn unused_args(extra_args: &str) -> Vec<String> {
    let name = |text: &str| {
        text.trim_start_matches('"')
            .split(|c: char| c == '=' || c == '"' || c.is_whitespace())
            .next()
            .unwrap_or_default()
            .to_string()
    };
    let (mut unused, mut password) = (Vec::new(), None);
    for arg in split_args(extra_args) {
        let used = custom_arg(&arg).is_some();
        if !used {
            let option = name(&arg);
            let start = usize::from(option.starts_with('?'));
            let end = option[start..].find('?').map_or(option.len(), |at| start + at);
            unused.push(
                password
                    .as_ref()
                    .map_or_else(|| option[..end].to_string(), |before| format!("the text after {before}")),
            );
        }
        let secret = arg.split('?').map(name).find(|key| key.to_ascii_lowercase().contains("password"));
        // What follows a password is a part of it until something that is clearly an argument.
        if secret.is_some() || used {
            password = secret;
        }
    }
    unused.dedup();
    unused
}

/// What the custom launch options hold that isn't used, or isn't followed, as they are typed.
pub(crate) fn option_warnings(s: &Server) -> Vec<String> {
    option_findings(s).into_iter().map(|(_, warning)| warning).collect()
}

pub(crate) fn option_findings(s: &Server) -> Vec<(&'static str, String)> {
    if has_password_option(&s.extra_args) {
        return vec![("password-arguments", PASSWORD_ARGUMENT_WARNING.into())];
    }
    let unused = unused_args(&s.extra_args);
    let mut warnings = Vec::new();
    if !unused.is_empty() {
        warnings.push(("unused-arguments", format!("Left off the command line: {}. Each extra argument starts with a dash or a question mark, and only a -Name=value one can be in quotes with a space in it.", unused.join(", "))));
    }
    if !s.safe_map_name() {
        warnings.push(("unsafe-map-name", "The map name is empty or holds a space, slash, quote, ? or dots in a row, so the game may not load it and this app can't back up or wipe its world.".into()));
    }
    if alt_save_unusable(&s.extra_args) {
        warnings.push(("unsafe-save-folder", "?AltSaveDirectoryName isn't a folder name inside Saved, so if the game saves there this app can't back up, restore, wipe or protect that save folder.".into()));
    }
    warnings
}

/// Keep quoted text together. The settings page can inspect flags without allocating every frame.
pub(crate) fn argument_tokens(text: &str) -> impl Iterator<Item = &str> {
    let mut quoted = false;
    text.split(move |c: char| {
        quoted ^= c == '"';
        c.is_whitespace() && !quoted
    })
    .filter(|arg| !arg.is_empty())
}

pub(crate) fn split_args(text: &str) -> Vec<String> {
    argument_tokens(text).map(str::to_owned).collect()
}

/// The port of an address in exactly the form this app writes, `http://127.0.0.1:<port>/adminlist/<name>.txt`.
fn admin_link_port(link: &str) -> Option<u16> {
    let (port, path) = link.trim().trim_matches('"').strip_prefix("http://127.0.0.1:")?.split_once('/')?;
    let name = path.strip_prefix("adminlist/")?.strip_suffix(".txt")?;
    (!name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')).then_some(())?;
    port.parse().ok()
}

/// True when `link` is the admin list address this app wrote for `s`. That is only the exact address recorded when
/// it was written: another local service's list, on this app's port or any other, is never taken for it. A server
/// from before the record existed has none, so the form this app writes stands in until its next start records one.
pub fn owned_admin_link(link: &str, s: &Server) -> bool {
    let link = link.trim().trim_matches('"');
    if s.admin_list_written.is_empty() {
        s.admin_link_written && admin_link_port(link).is_some()
    } else {
        link == s.admin_list_written
    }
}

/// True when someone has pointed a managed server's admin list at another address by hand, which
/// means they no longer want this app to manage it.
pub fn admin_list_moved(s: &Server) -> bool {
    let text = crate::ini::read_text(&s.ini_dir().join("GameUserSettings.ini")).unwrap_or_default();
    admin_list_moved_in(s, &text)
}

fn admin_list_moved_in(s: &Server, text: &str) -> bool {
    s.manage_admins
        && s.admin_link_written
        && crate::ini::get(text, "ServerSettings", "AdminListURL").is_some_and(|link| {
            let link = link.trim().trim_matches('"');
            !link.is_empty() && !owned_admin_link(link, s)
        })
}

/// Only a file with nothing in it counts as new, so no one's settings are ever replaced.
fn or_new_server_settings(text: String) -> String {
    if text.trim().is_empty() {
        NEW_SERVER_SETTINGS.to_string()
    } else {
        text
    }
}

/// A log's first line holds the time it was opened, so a new log never matches an old one.
pub fn first_line(path: &std::path::Path) -> Option<String> {
    let mut line = Vec::new();
    // Bounded, as this runs while the live state is locked and a log with no line break could be huge.
    let file = std::io::Read::take(crate::ini::open_regular(path).ok()?, 4096);
    std::io::BufRead::read_until(&mut std::io::BufReader::new(file), b'\n', &mut line).ok()?;
    Some(String::from_utf8_lossy(&line).trim_end().to_string())
}

/// Writes the settings a start needs. Returns how many stray console port lines were removed.
pub fn apply_ini(s: &Server, index: usize, port: u16) -> std::io::Result<usize> {
    use crate::config::WaitingIni;
    not_held(s)?;
    validate_waiting(&s.pending_files, &s.pending_ini)?;
    let dir = s.ini_dir();
    let root = Path::new(&s.folder);
    let check_under = |path: &Path| {
        if s.folder.trim().is_empty() {
            Ok(())
        } else {
            crate::paths::ensure_inside(path, root).and_then(|()| crate::paths::reject_reparse_beneath(path, root))
        }
    };
    check_under(&dir)?;
    check_under(&dir.join(WaitingIni::Game.name()))?;
    check_under(&dir.join(WaitingIni::User.name()))?;
    if !s.ini_guards.is_empty() {
        return apply_checked(s, Some((index, port)));
    }
    let game = waiting_text(&dir, WaitingIni::Game, &s.pending_files, &s.pending_ini, crate::ini::decode_checked)?;
    let (base, original) = waiting_base(&dir, WaitingIni::User, &s.pending_files, crate::ini::decode_checked, u64::MAX)?;
    let (text, removed) = start_user_settings(base, s, index, port);
    std::fs::create_dir_all(&dir)?;
    check_under(&dir)?;
    if let Some((game, original)) = game {
        let dest = dir.join(WaitingIni::Game.name());
        check_under(&dest)?;
        crate::ini::write_unlocked(&dest, &crate::ini::encode_like(&original, &game))?;
    }
    let user_dest = dir.join(WaitingIni::User.name());
    check_under(&user_dest)?;
    crate::ini::write_unlocked(&user_dest, &crate::ini::encode_like(&original, &text))?;
    Ok(removed)
}

pub(crate) fn queued_over(s: &Server, file: &str, disk: &str) -> Option<String> {
    let kind = crate::config::WaitingIni::parse(file)?;
    let queued = s.pending_files.iter().rev().find(|[name, _]| name == file);
    if queued.is_none() && !s.pending_ini.iter().any(|row| row[0] == file) {
        return None;
    }
    let text = queued.map_or(disk, |row| row[1].trim_start_matches('\u{feff}')).to_owned();
    Some(waiting_entries(text, kind, &s.pending_ini))
}

pub(crate) fn preview_ini(s: &Server, file: &str, text: &str, index: usize, port: u16) -> Result<String, String> {
    use crate::config::WaitingIni;
    not_held(s).map_err(|e| e.to_string())?;
    validate_waiting(&s.pending_files, &s.pending_ini).map_err(|e| e.to_string())?;
    if text.contains('\0') || text.len() as u64 > crate::ini::MAX_LOCAL_BYTES {
        return Err("Invalid settings text or too large".into());
    }
    match WaitingIni::parse(file) {
        Some(WaitingIni::Game) => Ok(waiting_entries(text.to_owned(), WaitingIni::Game, &s.pending_ini)),
        Some(WaitingIni::User) => Ok(start_user_settings(text.to_owned(), s, index, port).0),
        None => Err("Unknown settings file".into()),
    }
}

fn start_user_settings(base: String, s: &Server, index: usize, port: u16) -> (String, usize) {
    let text = with_own_values(or_new_server_settings(base), s, index, port);
    let (text, removed) = crate::ini::keep_one(&text, "ServerSettings", "RCONPort", &s.rcon_port.to_string());
    (
        remove_unused_live_urls(waiting_entries(text, crate::config::WaitingIni::User, &s.pending_ini), s),
        removed,
    )
}

/// A password that was lost is blank here, and must never be written over the one the game has.
pub(crate) fn not_held(s: &Server) -> std::io::Result<()> {
    s.start_hold().map_or(Ok(()), |hold| Err(std::io::Error::other(hold)))
}

fn validate_waiting(files: &[[String; 2]], entries: &[[String; 4]]) -> std::io::Result<()> {
    use crate::config::WaitingIni;
    let valid = |name: &str| WaitingIni::parse(name).is_some();
    if files.iter().any(|[file, text]| !valid(file) || text.contains('\0'))
        || entries.iter().any(|[file, section, key, value]| {
            !valid(file)
                || section.is_empty()
                || key.is_empty()
                || section.contains(['\r', '\n', '\0', '[', ']'])
                || key.contains(['\r', '\n', '\0', '='])
                || value.contains(['\r', '\n', '\0'])
        })
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "The waiting settings batch contains an invalid file or entry; nothing was written",
        ));
    }
    Ok(())
}

// Keep only the three bytes needed to restore the source encoding, not a second copy of the INI.
type WaitingText = (String, [u8; 3]);

/// Decoder for guarded and legacy queue reads.
type Decode = fn(&[u8]) -> std::io::Result<String>;

/// The text a file's waiting edits apply over. More than `most` bytes of it is `FileTooLarge`, found without
/// reading the rest of the file.
fn waiting_base(
    dir: &Path,
    file: crate::config::WaitingIni,
    files: &[[String; 2]],
    decode: Decode,
    most: u64,
) -> std::io::Result<WaitingText> {
    use std::io::Read;
    let disk;
    let original = if let Some([_, text]) = files.iter().rfind(|[name, _]| name == file.name()) {
        text.as_bytes()
    } else {
        let mut bytes = Vec::new();
        match crate::ini::open_regular(&dir.join(file.name())) {
            Ok(opened) => {
                opened.take(most.min(crate::ini::MAX_LOCAL_BYTES) + 1).read_to_end(&mut bytes)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        };
        disk = bytes;
        disk.as_slice()
    };
    if original.len() as u64 > most.min(crate::ini::MAX_LOCAL_BYTES) {
        return Err(std::io::ErrorKind::FileTooLarge.into());
    }
    let text = decode(original)?;
    if text.contains('\0') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "The settings contain NUL characters; convert the file to UTF-8 before editing",
        ));
    }
    Ok((text, std::array::from_fn(|i| original.get(i).copied().unwrap_or_default())))
}

pub(crate) fn waiting_entries(mut text: String, file: crate::config::WaitingIni, entries: &[[String; 4]]) -> String {
    for [name, section, key, value] in entries.iter().filter(|e| e[0] == file.name()) {
        // A legacy single edit must not override a profile credential, regardless of padding or case.
        if crate::config::ManagedPassword::for_ini(name, section, key).is_none() {
            text = crate::ini::set(&text, section, key, value);
        }
    }
    text
}

fn waiting_text(
    dir: &Path,
    file: crate::config::WaitingIni,
    files: &[[String; 2]],
    entries: &[[String; 4]],
    decode: Decode,
) -> std::io::Result<Option<WaitingText>> {
    if !files.iter().any(|f| f[0] == file.name()) && !entries.iter().any(|e| e[0] == file.name()) {
        return Ok(None);
    }
    let (base, original) = waiting_base(dir, file, files, decode, u64::MAX)?;
    Ok(Some((waiting_entries(base, file, entries), original)))
}

/// A settings file as the next start would find it, what waits for it included. Empty when there is none.
pub(crate) fn text_with_waiting(s: &Server, file: &str) -> std::io::Result<String> {
    text_with_waiting_within(s, file, u64::MAX)
}

/// The same, refused with `FileTooLarge` when the text it starts from, waiting or on disk, is over `most` bytes.
pub(crate) fn text_with_waiting_within(s: &Server, file: &str, most: u64) -> std::io::Result<String> {
    let file = crate::config::WaitingIni::parse(file).ok_or_else(|| std::io::Error::other("not a settings file"))?;
    Ok(waiting_entries(
        waiting_base(&s.ini_dir(), file, &s.pending_files, crate::ini::decode_checked, most)?.0,
        file,
        &s.pending_ini,
    ))
}

/// The same for a file whose text on disk is already known. None when nothing waits for it.
pub(crate) fn waiting_over(s: &Server, index: usize, port: u16, file: &str, disk: &str) -> Option<String> {
    validate_waiting(&s.pending_files, &s.pending_ini).ok()?;
    let file = crate::config::WaitingIni::parse(file)?;
    let whole = s
        .pending_files
        .iter()
        .rfind(|[name, _]| name == file.name())
        .map(|[_, text]| text.trim_start_matches('\u{feff}'));
    if whole.is_none() && !s.pending_ini.iter().any(|entry| entry[0] == file.name()) {
        return None;
    }
    let base = whole.unwrap_or(disk).to_string();
    Some(match file {
        crate::config::WaitingIni::User => {
            // launch() gives a hand-edited admin list back to its owner before applying the batch.
            let released;
            let server = if admin_list_moved_in(s, disk) {
                released = Server {
                    manage_admins: false,
                    ..s.clone()
                };
                &released
            } else {
                s
            };
            start_user_settings(base, server, index, port).0
        }
        crate::config::WaitingIni::Game => waiting_entries(base, file, &s.pending_ini),
    })
}

/// Applies waiting changes without starting. A whole-file edit cannot override managed passwords.
pub(crate) fn apply_waiting(s: &Server) -> std::io::Result<usize> {
    use crate::config::WaitingIni;
    not_held(s)?;
    validate_waiting(&s.pending_files, &s.pending_ini)?;
    if !s.ini_guards.is_empty() {
        return apply_checked(s, None);
    }
    let dir = s.ini_dir();
    let game = waiting_text(&dir, WaitingIni::Game, &s.pending_files, &s.pending_ini, crate::ini::decode_checked)?;
    let user = waiting_text(&dir, WaitingIni::User, &s.pending_files, &s.pending_ini, crate::ini::decode_checked)?;
    std::fs::create_dir_all(&dir)?;
    for (file, text) in [(WaitingIni::Game, game), (WaitingIni::User, user)] {
        let Some((mut text, original)) = text else { continue };
        if file == WaitingIni::User {
            for (key, value) in [("ServerAdminPassword", &s.rcon_password), ("ServerPassword", &s.server_password)] {
                text = crate::ini::set(
                    &crate::ini::remove_key(&text, "ServerSettings", key).0,
                    "ServerSettings",
                    key,
                    value,
                );
            }
        }
        crate::ini::write_unlocked(&dir.join(file.name()), &crate::ini::encode_like(&original, &text))?;
    }
    Ok(s.pending_files.len() + s.pending_ini.len())
}

/// Render both files and persist the expected output digests before publishing
/// either one. A retry after a partial write can recognise its own first file.
fn apply_checked(s: &Server, start: Option<(usize, u16)>) -> std::io::Result<usize> {
    use crate::{config::WaitingIni, ini, ini_guard, settings_file};
    use std::io::Error;
    if s.ini_guards.keys().any(|file| WaitingIni::parse(file).is_none()) {
        return Err(Error::other("Unknown file in waiting settings"));
    }
    let mut outputs = Vec::new();
    let mut revisions = settings_file::Revisions::default();
    let mut removed = 0;
    for kind in [WaitingIni::Game, WaitingIni::User] {
        let file = kind.name();
        if !(settings_file::waiting_for(s, file) || kind == WaitingIni::User && start.is_some()) {
            continue;
        }
        let prior = ini_guard::read(s, file)?;
        let digest = prior.as_deref().map(crate::host::sha256_hex);
        let guard = ini_guard::prepare(s, file)?;
        let base = if let Some(intent) = &guard {
            if intent.revision != digest {
                return Err(Error::other(settings_file::FILE_CHANGED));
            }
            intent.text.clone()
        } else if let Some([_, whole]) = s.pending_files.iter().rev().find(|row| row[0] == file) {
            whole.clone()
        } else {
            let data = prior.as_deref().unwrap_or_default();
            ini::decode_checked(data)?
        };
        let text = match (kind, start) {
            (WaitingIni::User, Some((index, port))) => {
                let (text, count) = start_user_settings(base, s, index, port);
                removed = count;
                text
            }
            _ => {
                let mut text = waiting_entries(base, kind, &s.pending_ini);
                if kind == WaitingIni::User {
                    for (key, value) in [("ServerAdminPassword", &s.rcon_password), ("ServerPassword", &s.server_password)] {
                        text = ini::set(&ini::remove_key(&text, "ServerSettings", key).0, "ServerSettings", key, value);
                    }
                }
                text
            }
        };
        if text.contains('\0') || ini::encode_like(prior.as_deref().unwrap_or_default(), &text).len() as u64 > ini::MAX_LOCAL_BYTES {
            return Err(Error::other("Invalid or oversized waiting file"));
        }
        if let Some(guard) = guard {
            guard.record(&text)?;
            if let Some(bytes) = &prior {
                ini_guard::keep_revision(s, file, bytes)?;
            }
        }
        revisions[settings_file::slot(file)] = digest;
        outputs.push((file, text));
    }
    let result = settings_file::write_files(s, &outputs, Some(revisions));
    if let Some(error) = result.error {
        return Err(error);
    }
    if !result.held.is_empty() || !result.skipped.is_empty() {
        return Err(Error::other("An INI file changed or is in use. Waiting edits were retained."));
    }
    Ok(if start.is_some() {
        removed
    } else {
        s.pending_files.len() + s.pending_ini.len()
    })
}

/// When the two ini files were last written, used to spot changes that need a restart.
pub fn ini_stamps(s: &Server) -> [Option<std::time::SystemTime>; 2] {
    let dir = s.ini_dir();
    ["Game.ini", "GameUserSettings.ini"].map(|name| std::fs::metadata(dir.join(name)).and_then(|m| m.modified()).ok())
}

/// A rule only covers one server's program, so each install needs a rule of its own.
fn firewall_rule_name(s: &Server) -> String {
    format!("{FIREWALL_RULE} ({})", s.folder)
}

/// Any enabled inbound allow rule for this
/// exact program will do, whatever it's called, such as one Windows made when it first ran.
/// PowerShell reads the rules the same on every Windows language, unlike netsh's text.
/// Err when Windows didn't answer in time.
const FIREWALL_CHECK_ENV: &str = "ARK_HUB_FW_PROGRAM";
const FIREWALL_CHECK_SCRIPT: &str = "@(Get-NetFirewallApplicationFilter -Program $env:ARK_HUB_FW_PROGRAM -ErrorAction SilentlyContinue | Get-NetFirewallRule | Where-Object { $_.Enabled -eq 'True' -and $_.Direction -eq 'Inbound' -and $_.Action -eq 'Allow' }).Count";

#[cfg(windows)]
fn firewall_tools() -> Result<(std::process::Command, String), String> {
    let netsh = crate::process::system_directory()
        .map_err(|error| error.to_string())?
        .join("netsh.exe");
    let netsh = netsh.to_str().ok_or("The Windows system directory isn't valid Unicode")?;
    Ok((
        crate::process::windows_powershell().map_err(|error| error.to_string())?,
        netsh.to_owned(),
    ))
}

#[cfg(not(windows))]
fn firewall_tools() -> Result<(std::process::Command, String), String> {
    Err("Windows Firewall is unavailable on this platform.".into())
}

fn allowed_already(mut powershell: std::process::Command, program: &Path) -> Result<bool, String> {
    match output_within(
        powershell.env(FIREWALL_CHECK_ENV, program).arg(FIREWALL_CHECK_SCRIPT),
        FIREWALL_LIMIT,
    ) {
        Err(error) if error.kind() == std::io::ErrorKind::TimedOut => Err(error.to_string()),
        output => Ok(output.is_ok_and(|out| {
            out.status.success()
                && String::from_utf8_lossy(&out.stdout)
                    .trim()
                    .parse::<u32>()
                    .is_ok_and(|count| count > 0)
        })),
    }
}

/// How long Windows gets for each step of the firewall check, which a start waits for.
const FIREWALL_LIMIT: std::time::Duration = std::time::Duration::from_secs(20);

/// What a command prints, ending it if it takes longer than `limit`.
fn output_within(command: &mut std::process::Command, limit: std::time::Duration) -> std::io::Result<std::process::Output> {
    use std::process::Stdio;
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    let mut pipe = child.stdout.take();
    let (sent, received) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut text = Vec::new();
        if let Some(pipe) = pipe.as_mut() {
            let _ = std::io::Read::read_to_end(pipe, &mut text);
        }
        let _ = sent.send(text);
    });
    let until = std::time::Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait()? {
            // Something it started can keep the pipe open after it has gone.
            let stdout = received.recv_timeout(std::time::Duration::from_secs(2)).unwrap_or_default();
            return Ok(std::process::Output {
                status,
                stdout,
                stderr: Vec::new(),
            });
        }
        if std::time::Instant::now() >= until {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, format!("Windows didn't answer in {} seconds, so the firewall rule wasn't checked. Players on other PCs may not be able to join without it.", limit.as_secs())));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// The netsh steps, tried in order until one works, that leave an inbound allow rule for `program`. A rule
/// of this name that exists but is turned off, blocks, or names another program is changed in place;
/// if that finds nothing to change, or there was no rule, a new one is added.
fn firewall_steps(name: &str, program: &str, named_exists: bool) -> Vec<Vec<String>> {
    let to_strings = |parts: &[&str]| parts.iter().map(|p| (*p).to_string()).collect::<Vec<_>>();
    let program = format!("program={program}");
    let mut steps = Vec::new();
    if named_exists {
        steps.push(to_strings(&[
            "set",
            "rule",
            name,
            "dir=in",
            "new",
            &program,
            "action=allow",
            "enable=yes",
        ]));
    }
    steps.push(to_strings(&["add", "rule", name, "dir=in", "action=allow", &program]));
    steps
}

/// The elevated call uses a single Windows command line. Never let a configured
/// folder close a quoted argument or turn the program into a wildcard or variable.
fn firewall_program(s: &Server) -> Result<PathBuf, String> {
    let folder = Path::new(&s.folder);
    if !folder.is_absolute()
        || s.folder.contains(['"', '*', '?', '%', '<', '>', '|'])
        || s.folder.chars().any(char::is_control)
        || folder.components().any(|part| part == std::path::Component::ParentDir)
    {
        return Err("Choose a full server folder without wildcards, variables or parent references before adding a firewall rule.".into());
    }
    Ok(s.server_exe())
}

/// Makes sure an inbound allow rule covers the server's program, adding or repairing one if not.
/// Needs the app to run as administrator.
pub fn firewall_rule(s: &Server) -> Result<(), String> {
    if crate::roots::test_run() {
        return Err("Test runs cannot change Windows Firewall.".into());
    }
    let server_exe = firewall_program(s)?;
    let (powershell, netsh) = firewall_tools()?;
    let system = Path::new(&netsh).parent().ok_or("Windows did not return a system directory.")?;
    let run = |args: &[String]| {
        output_within(
            crate::process::hidden(&netsh)
                .current_dir(system)
                .args(["advfirewall", "firewall"])
                .args(args),
            FIREWALL_LIMIT,
        )
    };
    let name = firewall_rule_name(s);
    // Having a rule of the right name proves nothing: it may be off, block, or name an old program.
    if allowed_already(powershell, &server_exe)? {
        return Ok(());
    }
    let named_exists = run(&["show".into(), "rule".into(), name.clone()])
        .map_err(|e| e.to_string())?
        .status
        .success();
    let program = server_exe.display().to_string();
    let mut added = None;
    for step in firewall_steps(&name, &program, named_exists) {
        let done = run(&step).map_err(|e| e.to_string())?;
        if done.status.success() {
            return Ok(());
        }
        added = Some(done);
    }
    let program = format!("program={program}");
    let Some(added) = added else {
        return Err("Could not add the firewall rule.".into());
    };
    // netsh says why on stdout, which the message below leaves out.
    let said = String::from_utf8_lossy(&added.stdout);
    crate::engine::write_app_log(&s.name, &format!("Windows didn't add the firewall rule: {}", said.trim()));
    if crate::process::is_elevated() {
        return Err("Could not add the firewall rule. Add it by hand in Windows Defender Firewall.".into());
    }
    // Without administrator rights, Windows asks the person once per server each run. The question
    // waits for an answer, so it runs on its own thread and the server starts meanwhile.
    static ASKED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    {
        let mut asked = ASKED.lock().unwrap_or_else(|e| e.into_inner());
        if asked.contains(&s.folder) {
            return Err("The firewall rule is still missing, so players on other PCs may not be able to join. Allow it when Windows asks, or run the app as administrator.".into());
        }
        asked.push(s.folder.clone());
    }
    let args = format!("advfirewall firewall add rule \"{name}\" dir=in action=allow \"{program}\"");
    std::thread::spawn(move || {
        if !crate::process::run_elevated(&netsh, &args) {
            crate::engine::write_app_log(
                "app",
                "The firewall rule wasn't added, as Windows' permission question was declined.",
            );
        }
    });
    Err("Asking Windows for permission to add the firewall rule, so players on other PCs can join.".into())
}

/// Moves one log into the archive, named after when it was last written.
fn archive_one(log: &Path, base: &str, archive: &Path) -> std::io::Result<()> {
    let meta = match std::fs::symlink_metadata(log) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !meta.is_file() || crate::paths::is_reparse(&meta) {
        return Ok(());
    }
    let written: chrono::DateTime<chrono::Local> = meta.modified()?.into();
    let name = format!("{base}-backup-{}", written.format("%Y.%m.%d-%H.%M.%S"));
    let mut target = archive.join(format!("{name}.log"));
    let mut copy = 2;
    while std::fs::symlink_metadata(&target).is_ok() {
        target = archive.join(format!("{name}-{copy}.log"));
        copy += 1;
    }
    crate::paths::ensure_inside(&target, archive)?;
    crate::paths::reject_reparse_beneath(&target, archive)?;
    std::fs::rename(log, target)
}

/// Sort key for an archived log: the stamp after `-backup-`.
fn archive_key(path: &Path) -> String {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    stem.split_once("-backup-").map_or(String::new(), |(_, stamp)| stamp.to_string())
}

/// Moves the last server logs aside before a start, keeping the newest 50.
pub fn archive_log(s: &Server) -> std::io::Result<()> {
    let log = s.log_file();
    let Some(dir) = log.parent() else { return Ok(()) };
    let root = Path::new(&s.folder);
    let check_under = |path: &Path| {
        if s.folder.trim().is_empty() {
            Ok(())
        } else {
            crate::paths::ensure_inside(path, root).and_then(|()| crate::paths::reject_reparse_beneath(path, root))
        }
    };
    let archive = dir.join("Archive");
    check_under(dir)?;
    check_under(&archive)?;
    check_under(&log)?;
    let second = dir.join("ShooterGame_2.log");
    check_under(&second)?;
    std::fs::create_dir_all(&archive)?;
    check_under(&archive)?;
    archive_one(&log, "ShooterGame", &archive)?;
    archive_one(&second, "ShooterGame_2", &archive)?;
    let mut names: Vec<PathBuf> = std::fs::read_dir(&archive)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| !archive_key(p).is_empty())
        .collect();
    names.sort_by_key(|p| std::cmp::Reverse(archive_key(p)));
    for old in names.into_iter().skip(LOGS_KEPT) {
        crate::paths::ensure_inside(&old, &archive)?;
        crate::paths::reject_reparse_beneath(&old, &archive)?;
        if std::fs::symlink_metadata(&old).is_ok_and(|m| m.is_file() && !crate::paths::is_reparse(&m)) {
            std::fs::remove_file(old)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_blank_left_by_a_lost_password_is_never_written_over_the_games_own() {
        let root = std::env::temp_dir().join(format!("hub-cfg01-ini-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let server = Server {
            folder: root.to_string_lossy().into_owned(),
            missing_secrets: vec!["join password".into()],
            rcon_password: "own".into(),
            pending_files: vec![["GameUserSettings.ini".into(), "[ServerSettings]\nServerPassword=\n".into()]],
            ..Server::default()
        };
        std::fs::create_dir_all(server.ini_dir()).unwrap();
        let file = server.ini_dir().join("GameUserSettings.ini");
        let text = "[ServerSettings]\nServerPassword=good\n";
        std::fs::write(&file, text).unwrap();
        assert!(apply_ini(&server, 0, 8765).unwrap_err().to_string().contains("join password"));
        assert!(apply_waiting(&server).unwrap_err().to_string().contains("join password"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn invalid_replay_batch_leaves_even_its_valid_entries_untouched() {
        let root = std::env::temp_dir().join(format!("hub-invalid-queue-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let server = Server {
            folder: root.to_string_lossy().into_owned(),
            pending_files: vec![["Game.ini".into(), "[Config]\nRate=2\n".into()]],
            pending_ini: vec![["Other.ini".into(), "Config".into(), "Rate".into(), "3".into()]],
            ..Server::default()
        };
        let dir = server.ini_dir();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Game.ini"), b"old").unwrap();
        assert!(apply_ini(&server, 0, 8765).is_err());
        assert!(apply_waiting(&server).is_err());
        assert_eq!(std::fs::read(dir.join("Game.ini")).unwrap(), b"old");
        assert!(!dir.join("Other.ini").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ini_replay_refuses_lossy_decoding_before_writing_either_file() {
        let root = std::env::temp_dir().join(format!("hub-replay-bad-encoding-{}", crate::config::new_id()));
        let server = Server {
            folder: root.to_string_lossy().into_owned(),
            pending_files: vec![["Game.ini".into(), "[Config]\nRate=2\n".into()]],
            pending_ini: vec![[
                "GameUserSettings.ini".into(),
                "ServerSettings".into(),
                "XPMultiplier".into(),
                "2".into(),
            ]],
            ..Server::default()
        };
        let dir = server.ini_dir();
        let game = dir.join("Game.ini");
        let user = dir.join("GameUserSettings.ini");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&game, b"[Config]\nRate=1\n").unwrap();
        for malformed in [b"\xff\xfe\x61".as_slice(), b"[\0A\0]\0".as_slice()] {
            std::fs::write(&user, malformed).unwrap();
            for apply_now in [false, true] {
                let result = if apply_now {
                    apply_waiting(&server)
                } else {
                    apply_ini(&server, 0, 8765)
                };
                assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::InvalidData);
                assert_eq!(std::fs::read(&game).unwrap(), b"[Config]\nRate=1\n");
                assert_eq!(std::fs::read(&user).unwrap(), malformed);
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ini_replay_keeps_the_encoding_and_reads_a_queued_bom_before_editing() {
        let root = std::env::temp_dir().join(format!("hub-replay-encoding-{}", crate::config::new_id()));
        let mut server = Server {
            folder: root.to_string_lossy().into_owned(),
            pending_ini: vec![
                ["Game.ini".into(), "Config".into(), "Rate".into(), "2".into()],
                [
                    "GameUserSettings.ini".into(),
                    "ServerSettings".into(),
                    "XPMultiplier".into(),
                    "2".into(),
                ],
            ],
            ..Server::default()
        };
        let dir = server.ini_dir();
        let game = dir.join("Game.ini");
        let user = dir.join("GameUserSettings.ini");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&game, crate::ini::encode_like(b"\xfe\xff", "[Config]\r\nName=café\r\nRate=1\r\n")).unwrap();
        server.pending_files.push([
            "GameUserSettings.ini".into(),
            "\u{feff}[ServerSettings]\r\nXPMultiplier=1\r\n".into(),
        ]);
        apply_ini(&server, 0, 8765).unwrap();
        apply_waiting(&server).unwrap();
        assert_eq!(
            std::fs::read(&game).unwrap(),
            crate::ini::encode_like(b"\xfe\xff", "[Config]\r\nName=café\r\nRate=2\r\n")
        );
        let bytes = std::fs::read(&user).unwrap();
        assert!(bytes.starts_with(b"\xef\xbb\xbf"));
        let text = crate::ini::decode_checked(&bytes).unwrap();
        assert_eq!(text.matches("[ServerSettings]").count(), 1);
        assert_eq!(crate::ini::get(&text, "ServerSettings", "XPMultiplier").as_deref(), Some("2"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn advanced_password_edit_updates_the_profile_and_wins_on_next_start() {
        let root = std::env::temp_dir().join(format!("hub-advanced-password-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut server = Server {
            folder: root.to_string_lossy().into_owned(),
            server_password: "join-fixture".into(),
            pending_files: vec![[
                "GameUserSettings.ini".into(),
                "[ServerSettings]\nServerAdminPassword=old-file\n".into(),
            ]],
            pending_ini: vec![[
                "GameUserSettings.ini".into(),
                " sErVeRsEtTiNgS ".into(),
                "\tserveradminpassword ".into(),
                "old-entry".into(),
            ]],
            ..Server::default()
        };
        let password = crate::config::ManagedPassword::for_ini("GameUserSettings.ini", "ServerSettings", "ServerAdminPassword").unwrap();
        assert!(password.set(&mut server, "next-fixture".into()));
        assert!(server.pending_ini.is_empty());
        for (key, value) in [
            (" ServerAdminPassword ", "legacy-admin"),
            ("sErVeRpAsSwOrD\t", "legacy-join"),
            ("XPMultiplier", "2"),
        ] {
            server
                .pending_ini
                .push(["GameUserSettings.ini".into(), "ServerSettings".into(), key.into(), value.into()]);
        }
        for apply_now in [false, true] {
            if apply_now {
                apply_waiting(&server).unwrap();
            } else {
                apply_ini(&server, 0, 8765).unwrap();
            }
            let written = std::fs::read_to_string(server.ini_dir().join("GameUserSettings.ini")).unwrap();
            let value = |key| crate::ini::get(&written, "ServerSettings", key);
            assert_eq!(value("ServerAdminPassword").as_deref(), Some("next-fixture"));
            assert_eq!(value("ServerPassword").as_deref(), Some("join-fixture"));
            assert_eq!(value("XPMultiplier").as_deref(), Some("2"));
            assert!(!written.contains("legacy-admin") && !written.contains("legacy-join"));
        }
        assert!(crate::ini::hidden_setting("ServerAdminPassword", "next-fixture"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_start_never_converts_legacy_settings_without_review() {
        let root = std::env::temp_dir().join(format!("hub-ansi-ini-{}", crate::config::new_id()));
        let server = Server {
            folder: root.to_string_lossy().into_owned(),
            server_password: "join-fixture".into(),
            ..Server::default()
        };
        let dir = server.ini_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let user = dir.join("GameUserSettings.ini");
        let original = b"[ServerSettings]\r\nXPMultiplier=3\r\n[MessageOfTheDay]\r\nTitle=Caf\xe9 \x80\r\n";
        std::fs::write(&user, original).unwrap();
        // An edit that isn't a start still changes nothing.
        let edit = Server {
            pending_ini: vec![[
                "GameUserSettings.ini".into(),
                "ServerSettings".into(),
                "XPMultiplier".into(),
                "2".into(),
            ]],
            ..server.clone()
        };
        assert!(apply_waiting(&edit).is_err());
        assert_eq!(std::fs::read(&user).unwrap(), original);
        assert!(apply_ini(&server, 0, 8765).is_err());
        assert!(apply_ini(&edit, 0, 8765).is_err());
        assert_eq!(std::fs::read(&user).unwrap(), original);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_command_that_never_answers_is_given_up_on() {
        const CHILD: &str = "ARK_HUB_TEST_HANGING_COMMAND";
        if std::env::var_os(CHILD).is_some() {
            std::thread::sleep(std::time::Duration::from_secs(30));
            return;
        }
        let cmd = std::env::var("ComSpec").unwrap();
        let said = output_within(std::process::Command::new(&cmd).args(["/c", "echo hello& exit 3"]), FIREWALL_LIMIT).unwrap();
        assert!(String::from_utf8_lossy(&said.stdout).contains("hello") && said.status.code() == Some(3));
        // Use a sleeping child instead of relying on ping or leaving a grandchild behind.
        let mut sleeper = std::process::Command::new(std::env::current_exe().unwrap());
        sleeper
            .args(["--exact", "launch::tests::a_command_that_never_answers_is_given_up_on"])
            .env(CHILD, "1");
        let began = std::time::Instant::now();
        let error = output_within(&mut sleeper, std::time::Duration::from_secs(1)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(began.elapsed() < std::time::Duration::from_secs(10));
    }

    #[test]
    fn an_argument_in_quotes_is_used_and_one_that_cannot_be_is_named() {
        let s = Server {
            cluster_id: "c".into(),
            extra_args: r#""-ClusterDirOverride=D:\My Cluster\" "-Plain=1" "?ServerPVE=True""#.into(),
            ..Server::default()
        };
        let line = arguments(&s);
        // The game takes a value as quoted only when the quote comes straight after the =.
        assert!(line.contains(r#" -ClusterDirOverride="D:\My Cluster" "#), "{line}");
        assert!(line.contains(" -Plain=1") && line.contains("?ServerPVE=True "), "{line}");
        assert_eq!(effective(&s).cluster_dir, r"D:\My Cluster");
        assert!(unused_args(&s.extra_args).is_empty());
        // The port option of a copied server goes however it is written.
        assert_eq!(without_port_options(r#""-port=7790" -NoBattlEye"#), "-NoBattlEye");
        let odd = r#"ServerPVE=True TheIsland_WP?Foo=1 "-Two Words" "?ServerAdminPassword=a b" -kept ?Kept=1"#;
        let line = arguments(&Server {
            extra_args: odd.into(),
            ..Server::default()
        });
        assert!(
            !line.contains("Foo=1") && !line.contains("ServerPVE") && !line.contains("a b") && !line.contains("Two"),
            "{line}"
        );
        assert!(line.contains(" -kept") && line.contains("?Kept=1"));
        assert_eq!(
            unused_args(odd),
            ["ServerPVE", "TheIsland_WP", "-Two", "?ServerAdminPassword"],
            "named, with no value"
        );
        // However a password is typed, no part of it is shown.
        for typed in [
            "ServerAdminPassword=hunter2?Foo=1",
            "?ServerPassword=my hunter2 secret=hunter2 -NoBattlEye",
            "x?ServerAdminPassword=hunter2",
            "?ServerAdminPassword=\"a\" hunter2",
            "\"?ServerPassword=a hunter2\" hunter2",
        ] {
            let shown = option_warnings(&Server {
                extra_args: typed.into(),
                ..Server::default()
            })
            .join(" ");
            assert!(
                !shown.is_empty() && !shown.contains("hunter2") && !shown.contains("secret"),
                "{typed}: {shown}"
            );
        }
        // What isn't on the line doesn't say where the saves are.
        for left_out in [r#""?AltSaveDirectoryName=My Map""#, "AltSaveDirectoryName=MyMap"] {
            assert_eq!(alt_save_folder(left_out), None, "{left_out}");
        }
        assert_eq!(alt_save_folder(r#""?AltSaveDirectoryName=MyMap""#).as_deref(), Some("MyMap"));
    }

    #[test]
    fn a_line_quoted_by_another_launcher_still_says_where_that_run_saves() {
        for (line, folder) in [
            (r#""TheIsland_WP?AltSaveDirectoryName=My Map?Port=7777" -servergamelog"#, "My Map"),
            (r#""TheIsland_WP?listen?AltSaveDirectoryName=Last""#, "Last"),
        ] {
            let applied = world_on_line(&Server::default(), line).unwrap();
            assert!(applied.ends_with(std::path::Path::new(folder).join("TheIsland_WP/TheIsland_WP.ark")));
        }
    }

    #[test]
    fn a_pasted_map_name_or_address_with_a_space_around_it_keeps_the_line_whole() {
        let s = Server {
            map: "Svartalfheim_WP ".into(),
            custom_map: true,
            multihome_ip: " ".into(),
            ..Server::default()
        };
        let line = arguments(&s);
        assert!(line.starts_with("start Svartalfheim_WP?Port=7777"), "{line}");
        assert!(!line.contains("-MultiHome"), "{line}");
        assert!(s.saves_dir().ends_with("Svartalfheim"), "{}", s.saves_dir().display());
        for odd in ["My Map_WP", "Map?x=1", "\"Map_WP\""] {
            let odd = Server {
                map: odd.into(),
                custom_map: true,
                ..Server::default()
            };
            assert!(
                !odd.safe_map() && option_warnings(&odd).iter().any(|w| w.contains("map name")),
                "{}",
                odd.map
            );
        }
        assert!(option_warnings(&s).is_empty());
    }

    #[test]
    fn the_games_own_save_period_comes_from_its_file_and_line() {
        let root = crate::paths::TestDir::new("hub-autosave");
        let s = Server {
            folder: root.to_string_lossy().into_owned(),
            ..Server::default()
        };
        let every = |line: &str| autosave_period(line, &s).map(|every| every.as_secs());
        assert_eq!(every(""), None, "no file to tell by");
        std::fs::create_dir_all(s.ini_dir()).unwrap();
        for (ini, line, secs) in [
            ("", "TheIsland_WP?Port=7777", Some(900)),
            ("AutoSavePeriodMinutes=15.000000", "TheIsland_WP", Some(900)),
            ("AutoSavePeriodMinutes=7.5", "TheIsland_WP", Some(450)),
            (
                "AutoSavePeriodMinutes=30",
                "\"TheIsland_WP?listen?autosaveperiodminutes=6\" -log",
                Some(360),
            ),
            ("AutoSavePeriodMinutes=0", "TheIsland_WP", None),
            ("AutoSavePeriodMinutes=-1", "TheIsland_WP", None),
            ("AutoSavePeriodMinutes=never", "TheIsland_WP", None),
            ("AutoSavePeriodMinutes=inf", "TheIsland_WP", None),
        ] {
            std::fs::write(s.ini_dir().join("GameUserSettings.ini"), format!("[ServerSettings]\n{ini}\n")).unwrap();
            assert_eq!(every(line), secs, "{ini} {line}");
        }
    }

    #[test]
    fn only_an_empty_settings_file_gets_the_new_server_settings() {
        let fresh = super::or_new_server_settings(" \n".to_string());
        assert_eq!(
            crate::ini::get(&fresh, "ServerSettings", "AutoSavePeriodMinutes").as_deref(),
            Some("15")
        );
        assert_eq!(
            crate::ini::get(&fresh, "ServerSettings", "ForceGachaUnhappyInCaves").as_deref(),
            Some("True")
        );
        let mine = "[ServerSettings]\nAutoSavePeriodMinutes=5\n".to_string();
        assert_eq!(super::or_new_server_settings(mine.clone()), mine);
    }

    use super::*;

    #[test]
    fn a_quote_in_a_value_cannot_add_options() {
        assert_eq!(quoted(r#"a" -Flag="b"#), r#""a -Flag=b""#);
        assert_eq!(quoted("plain"), "plain");
    }

    #[test]
    fn a_reopened_server_keeps_the_line_it_really_started_with() {
        let server = Server::default();
        let ours = arguments(&server);
        assert_eq!(adopted_line(&format!("\"C:/a b/Ark.exe\" {ours}"), &server), ours);
        assert_eq!(adopted_line(&format!("C:/Ark.exe {ours}"), &server), ours);
        assert_eq!(
            adopted_line("\"C:/a b/Ark.exe\" Other_WP?listen -NoBattlEye", &server),
            "Other_WP?listen -NoBattlEye"
        );
        assert_eq!(adopted_line("C:/Ark.exe", &server), ours, "nothing to go on");
        assert!(started_without_live_settings(&adopted_line(
            "\"C:/a b/Ark.exe\" Other_WP?listen",
            &server
        )));
    }

    #[test]
    fn the_port_a_running_server_asks_on_is_read_from_its_settings() {
        assert_eq!(
            local_port("CustomDynamicConfigUrl=\"http://127.0.0.1:8765/dynamicconfig/a.ini\""),
            Some(8765)
        );
        assert_eq!(
            local_port("X=1\nAdminListURL=\"http://127.0.0.1:9000/adminlist/a.txt\"\n"),
            Some(9000)
        );
        assert_eq!(
            local_port("AdminListURL=\"http://127.0.0.1:9000/someone-elses.txt\""),
            None,
            "a link set by hand isn't this app's"
        );
        assert_eq!(local_port("AdminListURL=\"http://example.com/adminlist/a.txt\""), None);
    }

    #[test]
    fn a_server_started_without_live_settings_is_told_apart() {
        assert!(started_without_live_settings("TheIsland_WP?listen -NoBattlEye"));
        assert!(!started_without_live_settings("TheIsland_WP?listen -UseDynamicConfig"));
        assert!(!started_without_live_settings(""), "how it was started isn't known");
    }

    #[test]
    fn a_hand_set_admin_list_address_ends_local_management() {
        let dir = std::env::temp_dir().join(format!("hub-adminlink-{}", std::process::id()));
        let s = Server {
            folder: dir.to_string_lossy().into_owned(),
            manage_admins: true,
            admin_link_written: true,
            admin_list_written: "http://127.0.0.1:8765/adminlist/0.txt".into(),
            ..Server::default()
        };
        std::fs::create_dir_all(s.ini_dir()).unwrap();
        let ini = s.ini_dir().join("GameUserSettings.ini");
        assert!(!admin_list_moved(&s), "no file yet");
        std::fs::write(&ini, "[ServerSettings]\nAdminListURL=\"http://127.0.0.1:8765/adminlist/0.txt\"\n").unwrap();
        assert!(!admin_list_moved(&s), "this app's own address");
        std::fs::write(&ini, "[ServerSettings]\nAdminListURL=\"https://example.org/admins.txt\"\n").unwrap();
        assert!(admin_list_moved(&s));
        std::fs::write(&ini, "[ServerSettings]\nAdminListURL=\"http://127.0.0.1:8765/adminlist/zzz.txt\"\n").unwrap();
        assert!(
            admin_list_moved(&s),
            "another program's address in this app's form is still a hand edit"
        );
        std::fs::write(&ini, "[ServerSettings]\nAdminListURL=\"http://127.0.0.1:8765/adminlist/0.txt\"\n").unwrap();
        std::fs::write(&ini, "[ServerSettings]\nAdminListURL=\"https://example.org/admins.txt\"\n").unwrap();
        assert!(!admin_list_moved(&Server {
            manage_admins: false,
            ..s.clone()
        }));
        assert!(
            !admin_list_moved(&Server {
                admin_link_written: false,
                ..s.clone()
            }),
            "just taken over from that link"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn turning_managed_admins_off_removes_only_the_apps_own_link() {
        let own = "[ServerSettings]\nAdminListURL=\"http://127.0.0.1:8765/adminlist/abc.txt\"\nRCONPort=1\n";
        let off = Server {
            manage_admins: false,
            admin_list_written: "http://127.0.0.1:8765/adminlist/abc.txt".into(),
            ..Server::default()
        };
        let out = with_own_values(own.to_string(), &off, 0, 8765);
        assert!(
            crate::ini::get(&out, "ServerSettings", "AdminListURL").is_none(),
            "the app's address must go: {out}"
        );
        assert_eq!(
            crate::ini::get(&out, "ServerSettings", "RCONPort").as_deref(),
            Some("27020"),
            "other settings are still written"
        );
        // A link someone else owns stays, and a managed server still gets its own.
        let external = "[ServerSettings]\nAdminListURL=\"https://example.org/admins.txt\"\n";
        let out = with_own_values(external.to_string(), &off, 0, 8765);
        assert_eq!(
            crate::ini::get(&out, "ServerSettings", "AdminListURL").as_deref(),
            Some("\"https://example.org/admins.txt\"")
        );
        let on = Server {
            manage_admins: true,
            ..Server::default()
        };
        let out = with_own_values(own.to_string(), &on, 0, 8765);
        assert_eq!(
            crate::ini::get(&out, "ServerSettings", "AdminListURL").as_deref(),
            Some("\"http://127.0.0.1:8765/adminlist/0.txt\"")
        );
        // Another program's list, on another port or on this app's own port in this app's form, is not what was
        // written, so it is never removed.
        for other in ["http://127.0.0.1:9000/adminlist/abc.txt", "http://127.0.0.1:8765/adminlist/zzz.txt"] {
            let text = format!("[ServerSettings]\nAdminListURL=\"{other}\"\n");
            let out = with_own_values(text, &off, 0, 8765);
            assert_eq!(
                crate::ini::get(&out, "ServerSettings", "AdminListURL"),
                Some(format!("\"{other}\"")),
                "{other} belongs to someone else"
            );
        }
        // After the hub's port changes, the address written on the old port is still the one removed.
        let old_port = "[ServerSettings]\nAdminListURL=\"http://127.0.0.1:8765/adminlist/abc.txt\"\n";
        assert!(crate::ini::get(&with_own_values(old_port.into(), &off, 0, 9100), "ServerSettings", "AdminListURL").is_none());
        // What a start records is what it wrote.
        let named = Server {
            endpoint: "abc".into(),
            manage_admins: true,
            ..Server::default()
        };
        assert_eq!(admin_list_url(&named, 3, 8765), "http://127.0.0.1:8765/adminlist/abc.txt");
        assert!(ini_values(&named, 3, 8765)
            .iter()
            .any(|(_, key, value)| *key == "AdminListURL" && *value == "\"http://127.0.0.1:8765/adminlist/abc.txt\""));
    }

    #[test]
    fn a_copied_file_never_carries_the_sources_admin_list() {
        let source = "[ServerSettings]\nAdminListURL=\"http://127.0.0.1:8765/adminlist/source.txt\"\n";
        let ask = |copied: &str, before: &str, managed: bool| {
            let target = Server {
                manage_admins: managed,
                admin_list_written: "http://127.0.0.1:8765/adminlist/mine.txt".into(),
                ..Server::default()
            };
            let text = with_own_values(copied.to_string(), &target, 1, 8765);
            crate::ini::get(
                &with_destination_admin_list(text, before, &target),
                "ServerSettings",
                "AdminListURL",
            )
        };
        assert_eq!(ask(source, "", false), None, "an unmanaged destination reads no list");
        let own_before = "[ServerSettings]\nAdminListURL=\"http://127.0.0.1:8765/adminlist/mine.txt\"\n";
        assert_eq!(
            ask(source, own_before, false),
            None,
            "its own old address is gone with the management"
        );
        let external = "[ServerSettings]\nAdminListURL=\"https://example.org/admins.txt\"\n";
        assert_eq!(
            ask(source, external, false).as_deref(),
            Some("\"https://example.org/admins.txt\""),
            "its own outside list stays"
        );
        assert_eq!(
            ask(external, "", false),
            None,
            "a list the source used from outside isn't the destination's choice"
        );
        let managed = ask(source, "", true).unwrap();
        assert!(
            managed.contains("127.0.0.1:8765/adminlist/1.txt") && !managed.contains("source.txt"),
            "a managed destination gets its own address: {managed}"
        );
        let lookalike = "[ServerSettings]\nAdminListURL=\"http://127.0.0.1:8765/adminlist/zzz.txt\"\n";
        assert_eq!(
            ask(source, lookalike, false).as_deref(),
            Some("\"http://127.0.0.1:8765/adminlist/zzz.txt\""),
            "an address in the app's form that it didn't write stays"
        );
    }

    #[test]
    fn settings_copy_preserves_only_the_destinations_spectator_password() {
        let target = Server::default();
        let source = "[ServerSettings]\rSpectatorPassword=foreign1\r\n[ServerSettings]\nspectatorpassword=foreign2\n";
        let before = "[ServerSettings]\nSpectatorPassword=local\n";
        for input in [source, ""] {
            let copied = copied_game_user_settings(input.into(), before, &target, 1, 8765);
            assert!(!copied.contains("foreign"));
            assert_eq!(
                crate::ini::get(&copied, "ServerSettings", "SpectatorPassword").as_deref(),
                Some("local")
            );
        }
        let copied = copied_game_user_settings(source.into(), "", &target, 1, 8765);
        assert!(!copied.contains("foreign"));
        assert_eq!(crate::ini::get(&copied, "ServerSettings", "SpectatorPassword"), None);
    }

    #[test]
    fn an_empty_source_file_keeps_the_destinations_outside_admin_list() {
        let target = Server {
            manage_admins: false,
            ..Server::default()
        };
        let external = "[ServerSettings]\nAdminListURL=\"https://example.org/admins.txt\"\n";
        let copied = copied_game_user_settings(String::new(), external, &target, 1, 8765);
        assert_eq!(
            crate::ini::get(&copied, "ServerSettings", "AdminListURL").as_deref(),
            Some("\"https://example.org/admins.txt\"")
        );
        assert!(
            copied.contains("SessionName") || copied.len() > external.len(),
            "a new server's settings come with it: {copied}"
        );
        assert_eq!(
            copied_game_user_settings(String::new(), "", &target, 1, 8765),
            "",
            "with no list of its own an empty file stays empty"
        );
        let blank_url = "[ServerSettings]\nAdminListURL=\nRCONPort=1\n";
        let out = copied_game_user_settings(blank_url.to_string(), external, &target, 1, 8765);
        assert_eq!(
            crate::ini::get(&out, "ServerSettings", "AdminListURL").as_deref(),
            Some("\"https://example.org/admins.txt\""),
            "an empty source address changes nothing for the destination"
        );
    }

    #[test]
    fn club_ark_gets_its_mod_without_being_asked() {
        let club = Server {
            map: "BobsMissions_WP".into(),
            ..Server::default()
        };
        assert!(arguments(&club).contains("1005639"));
        assert!(!arguments(&Server::default()).contains("1005639"));
        let already = Server {
            mods: vec![1005639],
            ..club
        };
        assert_eq!(arguments(&already).matches("1005639").count(), 1);
    }

    #[test]
    fn every_server_gets_its_own_firewall_rule() {
        let server = |folder: &str| Server {
            folder: folder.into(),
            ..Server::default()
        };
        assert_eq!(
            firewall_rule_name(&server(r"C:\Servers\One")),
            r"name=ASA Dedicated Server (C:\Servers\One)"
        );
        assert_ne!(
            firewall_rule_name(&server(r"C:\Servers\One")),
            firewall_rule_name(&server(r"C:\Servers\Two"))
        );
    }

    #[test]
    fn a_message_of_the_day_stays_on_one_ini_line() {
        let server = Server {
            motd: "Welcome\r\nBe nice\nHave fun".into(),
            ..Server::default()
        };
        let values = ini_values(&server, 0, 8765);
        let (_, _, text) = values.iter().find(|(_, key, _)| *key == "Message").unwrap();
        assert_eq!(text, "Welcome\\nBe nice\\nHave fun");
    }

    #[test]
    fn custom_arguments_keep_quoted_text_together() {
        assert_eq!(split_args(r#"-a="D:\My Cluster"  -b"#), [r#"-a="D:\My Cluster""#, "-b"]);
        assert!(split_args("   ").is_empty());
    }

    #[test]
    fn the_extra_switches_are_added_only_when_ticked() {
        let line = arguments(&Server::default());
        assert!(![
            "NoHangDetection",
            "noantispeedhack",
            "ForceClampItemQuality",
            "ForceWipeTinkerExploit",
            "ForceClearItemTraits"
        ]
        .iter()
        .any(|f| line.contains(f)));
        let on = Server {
            no_hang_detection: true,
            no_anti_speed_hack: true,
            clamp_item_quality: true,
            wipe_tinker_exploit: true,
            wipe_tinker_exploit_no_dinos: true,
            clear_item_traits: true,
            ..Server::default()
        };
        let line = arguments(&on);
        let flags: Vec<&str> = line.split(' ').collect();
        for flag in [
            "-NoHangDetection",
            "-noantispeedhack",
            "-ForceClampItemQuality",
            "-ForceWipeTinkerExploit",
            "-ForceWipeTinkerExploitNoDinos",
            "-ForceClearItemTraits",
        ] {
            assert!(flags.contains(&flag), "{flag} missing from {line}");
        }
    }

    #[test]
    fn the_data_port_is_passed_only_when_set() {
        assert!(!arguments(&Server::default()).contains("UDPSocketPort"));
        assert!(arguments(&Server {
            udp_port: Some(27016),
            ..Server::default()
        })
        .contains(" -UDPSocketPort=27016"));
    }

    #[test]
    fn default_line_has_port_and_log_flag() {
        let line = arguments(&Server::default());
        assert!(line.starts_with("start TheIsland_WP?Port=7777?RCONEnabled=True"));
        assert!(line.contains("-NoGameAnalytics"));
        assert!(line.contains("-WinLiveMaxPlayers=32"));
        let plain = Server {
            omit_start: true,
            ..Server::default()
        };
        assert!(arguments(&plain).starts_with("TheIsland_WP?Port"));
        assert!(line.contains("-servergamelog"));
    }

    #[test]
    fn custom_argument_replaces_match() {
        let s = Server {
            extra_args: "-WinLiveMaxPlayers=5".into(),
            ..Server::default()
        };
        let line = arguments(&s);
        assert!(line.contains("-WinLiveMaxPlayers=5"));
        assert_eq!(line.matches("-WinLiveMaxPlayers").count(), 1);
    }

    #[test]
    fn custom_url_option_replaces_match_and_dynamic_flag_is_ignored() {
        let s = Server {
            extra_args: "?Port=9000 -UseDynamicConfig".into(),
            ..Server::default()
        };
        let line = arguments(&s);
        assert!(line.contains("?Port=9000"));
        assert!(!line.contains("?Port=7777"));
        assert!(!line.contains("-UseDynamicConfig"));
    }

    #[test]
    fn a_flag_with_a_question_mark_stays_a_flag() {
        let s = Server {
            extra_args: "-ClusterDirOverride=C:/what?".into(),
            ..Server::default()
        };
        let line = arguments(&s);
        assert!(line.contains(" -ClusterDirOverride=C:/what?") && !line.contains("?-ClusterDirOverride"));
    }

    #[test]
    fn cluster_always_names_its_folder() {
        let s = Server {
            cluster_id: "c1".into(),
            folder: "C:/Servers/A".into(),
            ..Server::default()
        };
        assert!(arguments(&s).contains("-ClusterDirOverride=C:/Servers"));
    }

    #[test]
    fn archive_moves_logs_and_keeps_fifty() {
        let dir = std::env::temp_dir().join(format!("hub-logs-{}", std::process::id()));
        let logs = dir.join("ShooterGame").join("Saved").join("Logs");
        let archive = logs.join("Archive");
        std::fs::create_dir_all(&archive).unwrap();
        for i in 0..55 {
            std::fs::write(archive.join(format!("ShooterGame-backup-2020.01.01-00.00.{i:02}.log")), "x").unwrap();
        }
        std::fs::write(logs.join("ShooterGame.log"), "new").unwrap();
        let s = Server {
            folder: dir.to_string_lossy().into_owned(),
            ..Server::default()
        };
        archive_log(&s).unwrap();
        assert!(!logs.join("ShooterGame.log").exists(), "logs are moved, not copied");
        assert_eq!(std::fs::read_dir(&archive).unwrap().count(), 50);
        assert!(!archive.join("ShooterGame-backup-2020.01.01-00.00.00.log").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn broadcast_mod_adds_itself_once_and_changes_the_command() {
        let s = Server {
            broadcast_mod: true,
            mods: vec![BROADCAST_MOD_ID],
            ..Server::default()
        };
        assert_eq!(arguments(&s).matches("950341").count(), 1);
        assert_eq!(broadcast(&s, "hi"), "ScriptCommand BroadcastMessage hi");
        assert_eq!(broadcast(&Server::default(), "hi"), "Broadcast hi");
    }

    #[test]
    fn edits_made_while_running_survive_to_the_next_start() {
        let dir = std::env::temp_dir().join(format!("hub-pending-{}", std::process::id()));
        let entry = ["Game.ini".to_string(), "S".to_string(), "K".to_string(), "9".to_string()];
        let s = Server {
            folder: dir.to_string_lossy().into_owned(),
            pending_ini: vec![entry],
            ..Server::default()
        };
        apply_ini(&s, 0, 8765).unwrap();
        let text = std::fs::read_to_string(s.ini_dir().join("Game.ini")).unwrap();
        assert_eq!(crate::ini::get(&text, "S", "K").as_deref(), Some("9"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_custom_map_brings_its_mod_and_dev_mods_are_marked() {
        let s = Server {
            custom_map: true,
            map: "Svartalfheim_WP".into(),
            map_mod: Some(5),
            mods: vec![1],
            dev_mods: vec![1],
            ..Server::default()
        };
        assert!(arguments(&s).contains("-mods=5,1-dev"));
        assert!(s.saves_dir().ends_with("Svartalfheim"));
    }

    #[test]
    fn a_save_folder_is_only_set_when_a_launch_keeps_its_name() {
        let set = |args: &str, folder: &str| with_save_folder(args, folder);
        assert_eq!(set("", "MyWorld").as_deref(), Some("?AltSaveDirectoryName=MyWorld"));
        // The other options stay, and an earlier folder goes.
        assert_eq!(
            set("-NoBattlEye ?AltSaveDirectoryName=Old?ServerPVE=true -clusterid=bay", "New").as_deref(),
            Some("-NoBattlEye ?ServerPVE=true -clusterid=bay ?AltSaveDirectoryName=New")
        );
        assert_eq!(set("?AltSaveDirectoryName=Old -log", USUAL_SAVES).as_deref(), Some("-log"));
        for folder in ["My World", "Logs", "a?listen", "World.", "a#b", ""] {
            assert_eq!(set("", folder), None, "{folder:?}");
        }
        let server = Server {
            map: "TheIsland_WP".into(),
            extra_args: set("", "MyWorld").unwrap(),
            ..Server::default()
        };
        assert!(arguments(&server).contains("?AltSaveDirectoryName=MyWorld"));
        assert!(server.saves_dir().ends_with("MyWorld/TheIsland_WP"));
    }

    #[test]
    fn an_alt_save_folder_in_the_launch_options_decides_where_saves_and_backups_are() {
        let s = Server {
            map: "TheIsland_WP".into(),
            extra_args: "-NoBattlEye ?AltSaveDirectoryName=MyMap ?ServerPVE=true".into(),
            ..Server::default()
        };
        assert!(arguments(&s).contains("?AltSaveDirectoryName=MyMap"));
        assert!(s.saves_dir().ends_with("MyMap/TheIsland_WP"));
        assert!(
            s.backups_dir().ends_with("SavedArks/MyMap"),
            "where backups were kept before the world was followed"
        );
        let apart = Server {
            backup_dir: "D:/Backups".into(),
            ..s.clone()
        };
        assert!(apart.backups_dir().ends_with("MyMap"));
        let joined = Server {
            extra_args: "?ServerPVE=true?altsavedirectoryname=\"Other\"".into(),
            ..s.clone()
        };
        assert!(joined.saves_dir().ends_with("Other/TheIsland_WP"));
        for bad in ["..", "a/b", "C:x", "...", ""] {
            let odd = Server {
                extra_args: format!("?AltSaveDirectoryName={bad}"),
                ..s.clone()
            };
            assert!(
                odd.saves_dir().ends_with("TheIsland_WP"),
                "{bad} must fall back to the map's folder"
            );
        }
        assert!(Server {
            extra_args: String::new(),
            ..s
        }
        .saves_dir()
        .ends_with("TheIsland_WP"));
    }

    #[test]
    fn a_save_folder_that_is_another_kind_of_folder_cant_be_followed() {
        for name in [
            "SavedArks",
            "savegames",
            "Config",
            "LOGS",
            "Crashes",
            "clusters",
            "SaveGames/x",
            "Logs\\x",
            "plain.",
            "a/plain ",
            "SAVEGA~1",
            "plain/",
        ] {
            let s = Server {
                map: "TheIsland_WP".into(),
                extra_args: format!("\"?AltSaveDirectoryName={name}\""),
                ..Server::default()
            };
            let typed = Server {
                extra_args: format!("?AltSaveDirectoryName=\"{name}\""),
                ..s.clone()
            };
            assert!(!typed.safe_map(), "{name}");
            assert!(name.contains(' ') || !s.safe_map(), "{name}");
        }
        for name in ["plain", "My Map", "Logs2", "a/Logs", "SavedArks2"] {
            assert!(
                Server {
                    map: "TheIsland_WP".into(),
                    extra_args: format!("?AltSaveDirectoryName=\"{name}\""),
                    ..Server::default()
                }
                .safe_map(),
                "{name}"
            );
        }
    }

    #[test]
    fn where_the_world_is_goes_by_what_the_launch_line_really_carries() {
        let s = |extra: &str| Server {
            folder: "C:/asa".into(),
            map: "TheIsland_WP".into(),
            extra_args: extra.into(),
            ..Server::default()
        };
        let ignored = s("not-an-option?AltSaveDirectoryName=elsewhere");
        assert_eq!(
            ignored.saves_dir(),
            s("").saves_dir(),
            "a custom token left off the launch line cannot choose the world"
        );
        // Named twice with different folders, or as a flag, which one the game takes isn't known.
        for extra in [
            "?AltSaveDirectoryName=x ?A=1?AltSaveDirectoryName=y ?AltSaveDirectoryName=z",
            "?A=1?AltSaveDirectoryName=x ?B=1?AltSaveDirectoryName=y",
            "-AltSaveDirectoryName=x",
            "?AltSaveDirectoryName",
            "-foo=1?AltSaveDirectoryName=x",
        ] {
            assert!(!s(extra).safe_map(), "{extra}: {}", arguments(&s(extra)));
            assert!(option_warnings(&s(extra)).iter().any(|w| w.contains("save folder")), "{extra}");
        }
        // The launch line keeps only the last of these, or they say the same.
        for (extra, folder) in [
            ("?AltSaveDirectoryName=x ?AltSaveDirectoryName=y", "y"),
            ("?AltSaveDirectoryName=x ?A=1?AltSaveDirectoryName=X", "x"),
            ("?A=1?AltSaveDirectoryName=x", "x"),
        ] {
            assert!(s(extra).safe_map(), "{extra}");
            assert_eq!(
                s(extra).saves_dir(),
                std::path::Path::new("C:/asa/ShooterGame/Saved").join(folder).join("TheIsland_WP"),
                "{extra}"
            );
            assert_eq!(
                arguments(&s(extra)).matches("AltSaveDirectoryName").count(),
                if extra.ends_with('X') { 2 } else { 1 }
            );
            assert_eq!(
                world_on_line(&s(""), &arguments(&s(extra))).unwrap(),
                s(extra).saves_dir().join("TheIsland_WP.ark"),
                "a run is found by its line as its settings are"
            );
        }
    }

    #[test]
    fn p5_wa_nested_save_options_follow_host_directories() {
        let server = Server {
            folder: "/fixture".into(),
            ..Server::default()
        };
        let world = std::path::Path::new("/fixture/ShooterGame/Saved")
            .join("a")
            .join("b")
            .join("TheIsland_WP")
            .join("TheIsland_WP.ark");
        for name in ["a/b", r"a\b"] {
            let line = format!("start TheIsland_WP?AltSaveDirectoryName={name} -log");
            assert_eq!(world_on_line(&server, &line), Some(world.clone()));
        }
    }

    #[cfg(windows)]
    #[test]
    fn an_alt_save_folder_takes_the_place_of_savedarks_and_holds_a_folder_for_each_map() {
        // Seen on a live server: ?AltSaveDirectoryName=plain saved Saved\plain\TheIsland_WP\TheIsland_WP.ark.
        let s = Server {
            folder: "C:/asa".into(),
            map: "TheIsland_WP".into(),
            extra_args: "?AltSaveDirectoryName=plain".into(),
            ..Server::default()
        };
        assert_eq!(s.saves_dir(), std::path::Path::new("C:/asa/ShooterGame/Saved/plain/TheIsland_WP"));
        let line = "start TheIsland_WP?Port=7777?AltSaveDirectoryName=plain -log";
        assert_eq!(
            world_on_line(&s, line).unwrap(),
            std::path::Path::new("C:/asa/ShooterGame/Saved/plain/TheIsland_WP/TheIsland_WP.ark")
        );
        assert_eq!(
            world_on_line(&s, "start TheIsland_WP?Port=7777?AltSaveDirectoryName=..\\up -log"),
            None,
            "not the map's usual folder"
        );
        // Backups stay where they were kept, so those there stay found.
        for (option, folder) in [
            ("plain", "plain"),
            ("a/b", "TheIsland_WP"),
            ("..\\x", "TheIsland_WP"),
            ("Logs", "Logs"),
        ] {
            let kept = Server {
                extra_args: format!("?AltSaveDirectoryName={option}"),
                ..s.clone()
            };
            assert_eq!(
                kept.backups_dir(),
                std::path::Path::new("C:/asa/ShooterGame/Saved/SavedArks").join(folder),
                "{option}"
            );
            assert!(
                Server {
                    backup_dir: "D:/Backups".into(),
                    ..kept
                }
                .backups_dir()
                .ends_with(std::path::Path::new("Backups").join(folder)),
                "{option}"
            );
        }
        // Seen on a live server too: a/b and c\d save in folders below Saved.
        for deeper in ["a/b", "a\\b"] {
            let deeper = Server {
                extra_args: format!("?AltSaveDirectoryName={deeper}"),
                ..s.clone()
            };
            assert_eq!(
                deeper.saves_dir(),
                std::path::Path::new("C:/asa/ShooterGame/Saved/a/b/TheIsland_WP")
            );
            assert!(!option_warnings(&deeper).iter().any(|w| w.contains("save folder")));
        }
        assert_eq!(
            Server {
                extra_args: String::new(),
                ..s
            }
            .saves_dir(),
            std::path::Path::new("C:/asa/ShooterGame/Saved/SavedArks/TheIsland_WP")
        );
    }

    #[test]
    fn a_firewall_rule_of_the_right_name_is_repaired_not_trusted() {
        let steps = firewall_steps("ASA", "C:\\a\\Server.exe", true);
        assert_eq!(steps.len(), 2, "a repair, then adding a new rule if there was nothing to repair");
        assert_eq!(steps[0][..2], ["set", "rule"]);
        assert!(
            steps[0].contains(&"enable=yes".to_string())
                && steps[0].contains(&"action=allow".to_string())
                && steps[0].contains(&"program=C:\\a\\Server.exe".to_string())
        );
        assert_eq!(steps[1][..2], ["add", "rule"]);
        assert_eq!(firewall_steps("ASA", "C:\\a\\Server.exe", false).len(), 1);
    }

    #[test]
    fn a_map_whose_folder_would_be_the_whole_saves_folder_is_not_safe() {
        assert!(Server {
            map: "TheIsland_WP".into(),
            ..Server::default()
        }
        .safe_map());
        assert!(!Server {
            map: ".".into(),
            ..Server::default()
        }
        .safe_map());
        assert!(!Server {
            map: "_WP".into(),
            custom_map: true,
            ..Server::default()
        }
        .safe_map());
        assert!(Server {
            map: "Svartalfheim_WP".into(),
            custom_map: true,
            ..Server::default()
        }
        .safe_map());
        assert!(!Server {
            map: "C:Map".into(),
            ..Server::default()
        }
        .safe_map());
    }

    #[test]
    fn passive_mods_lead_the_mods_and_are_named_again() {
        let s = Server {
            mods: vec![1, 2, 3],
            passive_mods: vec![3, 2],
            disabled_mods: vec![2],
            ..Server::default()
        };
        let line = arguments(&s);
        assert!(line.contains("-mods=3,1 "), "{line}");
        assert!(line.contains("-passivemods=3 "), "{line}");
        assert!(!arguments(&Server {
            mods: vec![1],
            ..Server::default()
        })
        .contains("-passivemods"));
    }

    #[test]
    #[ignore = "emits production launch flags for tools/test_linux_mods.py"]
    fn emit_live_mod_fixture_flags() {
        let mut server = Server {
            mods: vec![1799095, 929420],
            auto_managed_mods: true,
            schedule_events: false,
            broadcast_mod: false,
            ..Server::default()
        };
        for disabled in [vec![], vec![1799095]] {
            server.disabled_mods = disabled;
            let flags: Vec<_> = split_args(&arguments(&server))
                .into_iter()
                .filter(|arg| arg.starts_with("-mods=") || arg == "-automanagedmods")
                .collect();
            println!("HUB_MOD_FLAGS {}", serde_json::to_string(&flags).unwrap());
        }
    }

    #[test]
    fn disabled_mods_stay_off_the_command_line() {
        let s = Server {
            mods: vec![1, 2],
            disabled_mods: vec![2],
            ..Server::default()
        };
        assert!(arguments(&s).contains("-mods=1 "));
    }

    #[test]
    fn the_mods_checked_for_updates_are_the_ones_the_run_loads() {
        let s = Server {
            mods: vec![1, 2],
            disabled_mods: vec![2],
            dev_mods: vec![1],
            map: CLUB_ARK_MAP.into(),
            custom_map: true,
            map_mod: Some(9),
            broadcast_mod: true,
            broadcast_mod_id: 950341,
            auto_managed_mods: true,
            ..Server::default()
        };
        assert_eq!(managed_mods(&arguments(&s)), Some((vec![9, 1, CLUB_ARK_MOD, 950341], vec![1])));
        let custom = Server {
            extra_args: "-mods=456-dev".into(),
            ..s.clone()
        };
        assert_eq!(
            managed_mods(&arguments(&custom)),
            Some((vec![456], vec![456])),
            "custom arguments replace the list"
        );
        assert_eq!(
            managed_mods(&arguments(&Server {
                auto_managed_mods: false,
                ..s.clone()
            })),
            None,
            "the game doesn't fetch them"
        );
        assert_eq!(
            managed_mods("x \"-a -automanagedmods\" -mods=1"),
            None,
            "a quoted value isn't the flag"
        );
        let flagged = Server {
            auto_managed_mods: false,
            extra_args: "-automanagedmods".into(),
            ..s
        };
        assert!(
            fetches_mods(&flagged) && managed_mods(&arguments(&flagged)).is_some(),
            "the page and the check follow the same rule"
        );
    }

    #[test]
    fn passive_only_ids_and_dev_flags_share_the_applied_launch_parser() {
        let server = Server::default();
        let passive = r#"TheIsland_WP -AutoManagedMods -PASSIVEMODS="12, 34-dev, 12""#;
        assert_eq!(managed_mods(passive), Some((vec![12, 34], vec![34])));
        assert_eq!(effective_line(passive, &server).mods, [12, 34]);
        let mixed = "-automanagedmods -mods=1 -mods=3-dev,4 -passivemods=4,5-dev";
        assert_eq!(managed_mods(mixed), Some((vec![3, 4, 5], vec![3, 5])));
        assert_eq!(effective_line(mixed, &server).mods, [3, 4, 5]);
        assert_eq!(
            managed_mods("-passivemods=12"),
            None,
            "loaded but not checked without effective fetching"
        );
        assert_eq!(
            managed_mods("-automanagedmods -passivemods=12 -AUTOMANAGEDMODS=false"),
            None,
            "an explicit replacement takes precedence"
        );
    }

    #[test]
    fn hosted_admin_list_points_at_this_app() {
        let s = Server {
            manage_admins: true,
            ..Server::default()
        };
        let values = ini_values(&s, 1, 8765);
        assert!(values
            .iter()
            .any(|(_, k, v)| *k == "AdminListURL" && v.contains("/adminlist/1.txt")));
        assert!(values.iter().any(|(_, k, v)| *k == "UpdateAllowedCheatersInterval" && v == "30"));
    }

    #[test]
    fn rcon_password_is_the_admin_password() {
        let s = Server {
            rcon_password: "pw".into(),
            ..Server::default()
        };
        let values = ini_values(&s, 0, 8765);
        assert!(values.iter().any(|(_, k, v)| *k == "ServerAdminPassword" && v == "pw"));
        assert!(!values.iter().any(|(_, k, _)| *k == "CustomDynamicConfigUrl"));
    }

    #[test]
    fn a_repeated_password_line_never_keeps_another_value() {
        let s = Server {
            rcon_password: "own".into(),
            server_password: "join".into(),
            ..Server::default()
        };
        let text = "[ServerSettings]\nServerAdminPassword=theirs\nServerPassword=theirs\nXPMultiplier=2\nServerAdminPassword=theirs2\nServerPassword=theirs2\n";
        let out = with_own_values(text.into(), &s, 0, 8765);
        assert!(!out.contains("theirs"), "{out}");
        assert_eq!(
            (
                crate::ini::count_key(&out, "ServerSettings", "ServerAdminPassword"),
                crate::ini::count_key(&out, "ServerSettings", "ServerPassword")
            ),
            (1, 1)
        );
        assert!(out.contains("ServerAdminPassword=own") && out.contains("ServerPassword=join") && out.contains("XPMultiplier=2"));
    }

    #[test]
    fn dynamic_config_adds_flag_and_url() {
        let s = Server {
            dynamic_enabled: true,
            ..Server::default()
        };
        assert!(arguments(&s).contains("-UseDynamicConfig"));
        assert!(ini_values(&s, 2, 8765).iter().any(|(_, _, v)| v.contains("/dynamicconfig/2.ini")));
        let named = Server {
            endpoint: "abc".into(),
            ..s
        };
        assert!(ini_values(&named, 2, 9000)
            .iter()
            .any(|(_, _, v)| v.contains("127.0.0.1:9000/dynamicconfig/abc.ini")));
    }

    #[test]
    fn disabled_restart_removes_own_live_links_without_clobbering_external_settings() {
        let s = Server {
            endpoint: "server-one".into(),
            ..Server::default()
        };
        let raw = "[ServerSettings]\nCustomDynamicConfigUrl=https://example.org/external.ini\n\
            customdynamicconfigurl=\"http://127.0.0.1:8765/dynamicconfig/0.ini\"\n\
            CustomLiveTuningUrl=\"http://127.0.0.1:9555/livetuning/server-one.json\"\n";
        assert!(has_own_live_urls(raw));
        let off = with_own_values(raw.into(), &s, 0, 9999);
        assert!(!has_own_live_urls(&off), "{off}");
        assert!(off.contains("https://example.org/external.ini"));
        assert!(!off.contains("127.0.0.1"));
        assert!(started_without_live_settings(&arguments(&s)));
        let rates_only = with_own_values(
            raw.into(),
            &Server {
                dynamic_enabled: true,
                ..s
            },
            0,
            9999,
        );
        assert!(rates_only.contains("/dynamicconfig/server-one.ini"));
        assert!(!rates_only.contains("/livetuning/"));
    }

    #[test]
    fn automatic_events_do_not_use_manual_flags_or_manual_mods_but_keep_ordinary_mods() {
        let date = chrono::NaiveDate::from_ymd_opt(2026, 9, 1).unwrap();
        let mut server = Server {
            active_event: "Birthday".into(),
            mods: vec![42, 927084],
            ..Server::default()
        };
        assert!(arguments_on(&server, date).contains("-ActiveEvent=Birthday"));
        server.schedule_events = true;
        assert!(!arguments_on(&server, date).contains("-ActiveEvent="));

        server.schedule_events = false;
        server.active_event.clear();
        server.manual_event_mod = Some(927091);
        let mods = |s: &Server, date| effective_line(&arguments_on(s, date), s).mods;
        assert_eq!(mods(&server, date), [42, 927084, 927091]);
        server.schedule_events = true;
        assert_eq!(
            mods(&server, date),
            [42, 927084],
            "the event-like ordinary mod has independent provenance"
        );
        server.schedule_events = false;
        assert_eq!(
            mods(&server, date),
            [42, 927084, 927091],
            "the manual choice is remembered when returning to manual mode"
        );
    }

    #[test]
    fn padded_event_mods_normalize_to_the_same_id_for_launch_and_retention() {
        let summer = chrono::NaiveDate::from_ymd_opt(2026, 7, 20).unwrap();
        let autumn = chrono::NaiveDate::from_ymd_opt(2026, 9, 5).unwrap();
        let mut server = Server {
            schedule_events: true,
            ..Server::default()
        };
        server.events[3].code = " 927091 \t".into();
        let mods = |s: &Server, date| effective_line(&arguments_on(s, date), s).mods;
        assert!(
            mods(&server, summer).contains(&927091),
            "a rule is usable even before persisting normalization"
        );
        assert!(crate::mods::needed_mods(&server).contains(&927091));
        assert!(server.fix_live_settings());
        assert_eq!(server.events[3].code, "927091");
        assert!(mods(&server, summer).contains(&927091));
        assert!(!mods(&server, autumn).contains(&927091));
        server.active_event = " 927091 ".into(); // Legacy picker wrote a padded mod ID in the flag.
        assert!(server.fix_live_settings());
        assert_eq!(server.manual_event_mod, Some(927091));
        assert!(server.active_event.is_empty());
        assert!(
            !mods(&server, autumn).contains(&927091),
            "automatic mode ignores the migrated manual selection"
        );
        server.schedule_events = false;
        assert!(mods(&server, autumn).contains(&927091));
    }

    #[test]
    fn an_admin_address_is_the_apps_own_only_when_it_is_the_one_recorded() {
        let written = |url: &str| Server {
            admin_list_written: url.into(),
            ..Server::default()
        };
        let s = written("http://127.0.0.1:9000/adminlist/abc.txt");
        assert!(owned_admin_link("http://127.0.0.1:9000/adminlist/abc.txt", &s));
        assert!(
            owned_admin_link("\"http://127.0.0.1:9000/adminlist/abc.txt\"", &s),
            "as it sits in the settings file"
        );
        assert!(
            !owned_admin_link("http://127.0.0.1:9000/adminlist/other.txt", &s),
            "the same port and form, but not what was written"
        );
        assert!(!owned_admin_link("http://example.com/adminlist/a.txt", &s));
        assert!(
            !owned_admin_link("http://127.0.0.1:9000/adminlist/abc.txt", &Server::default()),
            "nothing recorded, nothing owned"
        );
        // Servers from before the record existed fall back to the form this app writes, once it wrote one.
        let old = Server {
            admin_link_written: true,
            ..Server::default()
        };
        assert!(owned_admin_link("http://127.0.0.1:9000/adminlist/abc.txt", &old));
        assert!(
            !owned_admin_link("http://127.0.0.1:9000/adminlist/a/b.txt", &old)
                && !owned_admin_link("http://host/adminlist/?x=127.0.0.1:1", &old)
        );
    }

    #[test]
    fn notices_are_chat_or_an_advanced_message_with_the_quotes_taken_out() {
        let mut s = Server::default();
        assert_eq!(chat(&s, "Restart in 5"), "ServerChat Restart in 5");
        s.advanced_messages = true;
        assert_eq!(
            chat(&s, "Restart in 5"),
            "am.sendnotification 0 \"Restart in 5\" 30 60 255 255 0 /Game/PrimalEarth/UI/Inventory/Textures/IconToolTip.IconToolTip"
        );
        assert!(chat(&s, "say \"hi\"\nnow").starts_with("am.sendnotification 0 \"say 'hi' now\" 30 60"));
        let long = chat(&s, &"x".repeat(5000));
        assert!(long.len() < 500 && long.contains(&"x".repeat(NOTICE_MOST)) && !long.contains(&"x".repeat(NOTICE_MOST + 1)));
        assert!(
            chat(&s, "").starts_with("am.sendnotification 0 \"\" 30 60"),
            "empty text still builds a whole command"
        );
        assert_eq!(
            chat(
                &Server {
                    advanced_messages: false,
                    ..s.clone()
                },
                ""
            ),
            "ServerChat "
        );
    }

    #[test]
    fn the_respawn_flag_after_a_restart_is_only_for_that_start() {
        let s = Server::default();
        assert!(!arguments(&for_start(&s, false)).contains("-ForceRespawnDinos"));
        assert!(arguments(&for_start(&s, true)).contains("-ForceRespawnDinos"));
        assert!(!s.force_respawn_dinos, "the saved setting is not changed");
    }

    #[test]
    fn what_a_server_is_launched_with_follows_its_launch_options() {
        let s = Server {
            port: 7777,
            rcon_port: 27020,
            multihome_ip: "10.0.0.5".into(),
            cluster_id: "a".into(),
            cluster_dir: r"D:\Old".into(),
            mods: vec![1],
            ..Server::default()
        };
        let plain = effective(&s);
        assert_eq!(
            (
                plain.port,
                plain.rcon_port,
                plain.rcon_enabled,
                plain.multihome.as_str(),
                plain.udp_port
            ),
            (7777, 27020, true, "10.0.0.5", None)
        );
        assert_eq!(
            (plain.cluster_id.as_str(), plain.cluster_dir.as_str(), plain.mods.clone()),
            ("a", r"D:\Old", vec![1])
        );
        let custom = Server { extra_args: r#"?MaxPlayers=10?Port=7790?RCONPort=27030 ?rconenabled=false -multihome=0.0.0.0 -UDPSocketPort=27050 -clusterID=b -ClusterDirOverride="D:\New Cluster\" -MODS="2, 3-dev""#.into(), ..s.clone() };
        let launched = effective(&custom);
        assert_eq!(
            (
                launched.port,
                launched.rcon_port,
                launched.rcon_enabled,
                launched.multihome.as_str(),
                launched.udp_port
            ),
            (7790, 27030, false, "", Some(27050))
        );
        assert_eq!(
            (launched.cluster_id.as_str(), launched.cluster_dir.as_str(), launched.mods.clone()),
            ("b", r"D:\New Cluster", vec![2, 3])
        );
        assert_eq!(launched.rcon_host(), "127.0.0.1", "every address is reached on this PC");
        // A line found running that names no console port uses the one from the settings file.
        let found = effective_line("TheIsland_WP?Port=7800 -passivemods=9", &Server { rcon_port: 27040, ..s });
        assert_eq!(
            (found.port, found.rcon_port, found.multihome.as_str(), found.mods.clone()),
            (7800, 27040, "", vec![9])
        );
    }

    #[test]
    fn a_copy_drops_the_originals_port_options() {
        let source = Server {
            port: 7777,
            rcon_port: 27020,
            extra_args: "?MaxPlayers=10?Port=7790?RCONPort=27030 -UDPSocketPort=27050 -NoBattlEye".into(),
            ..Server::default()
        };
        let config = crate::config::Config {
            servers: vec![source.clone()],
            ..crate::config::Config::default()
        };
        let mut copy = source.clone();
        give_copy_ports(&config, &mut copy, &[]);
        assert_eq!(copy.extra_args, "?MaxPlayers=10 -NoBattlEye");
        assert!(
            copy.udp_port.is_some(),
            "the data port set in the source server's options gets one of its own"
        );
        assert!(!crate::checks::clash(&source, &copy));
        let (mine, theirs) = (crate::checks::ports(&copy), crate::checks::ports(&source));
        assert!(!mine.iter().any(|port| theirs.contains(port)), "{mine:?} and {theirs:?}");
    }

    #[test]
    fn every_port_form_the_launch_reads_is_dropped_from_a_copy() {
        // Copied profiles need fresh ports even when the source uses launch flags.
        let extra = "-port=7790 -RCONPort=27030 -RCONEnabled ?QueryPort=27015 -NoBattlEye";
        let source = Server {
            port: 7777,
            rcon_port: 27020,
            rcon_enabled: false,
            extra_args: extra.into(),
            ..Server::default()
        };
        let launched = effective(&source);
        assert_eq!((launched.port, launched.rcon_port, launched.rcon_enabled), (7790, 27030, true));
        assert_eq!(
            without_port_options(extra),
            "-RCONEnabled ?QueryPort=27015 -NoBattlEye",
            "only what the launch reads as a port"
        );
        let config = crate::config::Config {
            servers: vec![source.clone()],
            ..crate::config::Config::default()
        };
        let mut copy = source.clone();
        give_copy_ports(&config, &mut copy, &[]);
        assert!(!crate::checks::clash(&source, &copy));
        // A port a running server was started on stays taken until it restarts.
        let mut beside_running = source.clone();
        give_copy_ports(
            &crate::config::Config::default(),
            &mut beside_running,
            &[(false, 7777), (true, 27020)],
        );
        assert_eq!((beside_running.port, beside_running.rcon_port), (7778, 27021));
    }

    #[test]
    fn a_cluster_folder_at_a_drive_root_keeps_its_backslash() {
        let s = Server {
            folder: r"C:\Servers\A".into(),
            cluster_id: "a".into(),
            cluster_dir: r"D:\".into(),
            ..Server::default()
        };
        assert!(
            split_args(&arguments(&s)).contains(&r"-ClusterDirOverride=D:\".to_string()),
            "{}",
            arguments(&s)
        );
        assert_eq!(cluster_place(&s), ("a".to_string(), PathBuf::from(r"D:\")));
        let spaced = Server {
            cluster_dir: r"D:\My Cluster\".into(),
            ..s
        };
        assert!(
            arguments(&spaced).contains(r#"-ClusterDirOverride="D:\My Cluster""#),
            "no backslash before a closing quote"
        );
    }

    #[test]
    fn a_custom_argument_replacing_automanagedmods_stops_fetching() {
        let on = Server {
            auto_managed_mods: true,
            ..Server::default()
        };
        assert!(fetches_mods(&on));
        let replaced = Server {
            extra_args: "-automanagedmods=false".into(),
            ..on
        };
        assert!(!fetches_mods(&replaced), "{}", arguments(&replaced));
        assert!(managed_mods(&arguments(&replaced)).is_none(), "the same reading as a run's line");
        assert!(fetches_mods(&Server {
            auto_managed_mods: false,
            extra_args: "-AutoManagedMods".into(),
            ..Server::default()
        }));
    }

    #[test]
    fn an_address_with_its_port_is_masked_too() {
        assert_eq!(
            shown_line("join 203.0.113.9:7777 now", Some("203.0.113.9")),
            "join *.*.*.*:7777 now"
        );
        assert_eq!(shown_line("203.0.113.99:7777", Some("203.0.113.9")), "203.0.113.99:7777");
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn a_recorded_launch_line_is_used_only_for_its_own_run() {
        let root = std::env::temp_dir().join(format!("hub-record-{}", std::process::id()));
        let s = Server {
            folder: root.to_string_lossy().into_owned(),
            endpoint: "abc".into(),
            ..Server::default()
        };
        assert!(
            launch_record(&Server {
                endpoint: String::new(),
                ..s.clone()
            })
            .is_none(),
            "no id, no record"
        );
        let run = (4242, 133_000_000_000_000_000);
        record_launch(&s, run, "TheIsland_WP?Port=7790").unwrap();
        assert_eq!(recorded_launch(&s, Some(run)).as_deref(), Some("TheIsland_WP?Port=7790"));
        // A process started by hand within moments, or one given the same id later, isn't that run.
        assert_eq!(recorded_launch(&s, Some((4243, run.1))), None, "another process");
        assert_eq!(
            recorded_launch(&s, Some((run.0, run.1 + 1))),
            None,
            "the same id, created at another time"
        );
        assert_eq!(
            recorded_launch(&s, None),
            None,
            "a process Windows says nothing about can't be matched"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn secret_envelope_launch_record_survives_read_and_replace() {
        let root = crate::paths::scratch("secret-envelope-launch");
        let server = Server {
            folder: root.to_string_lossy().into_owned(),
            endpoint: "fixture".into(),
            ..Server::default()
        };
        let path = launch_record(&server).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let raw = crate::secure::linux_secret_fixture("launch_record");
        for raw in [&raw, &format!("{raw}{}", "a".repeat(256 << 10))] {
            std::fs::write(&path, raw).unwrap();
            assert!(launch_record_contents(&server).is_none());
            let error = record_launch(&server, (42, 7), "TheIsland_WP").unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
            #[cfg(windows)]
            assert_eq!(error.to_string(), "the launch record was saved on another system");
            assert_eq!(std::fs::read(&path).unwrap(), raw.as_bytes());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_launch_record_from_another_windows_account_is_kept() {
        let root = crate::paths::own_dir("foreign-dpapi-launch");
        let server = Server {
            folder: root.to_string_lossy().into_owned(),
            endpoint: "fixture".into(),
            ..Server::default()
        };
        record_launch(&server, (42, 7), "TheIsland_WP").unwrap();
        let path = launch_record(&server).unwrap();
        let before = std::fs::read(&path).unwrap();
        crate::secure::UNSEAL_FAILS.set(true);
        let opened = launch_record_contents(&server);
        let replaced = record_launch(&server, (42, 8), "TheCenter_WP");
        crate::secure::UNSEAL_FAILS.set(false);
        assert!(opened.is_none());
        assert_eq!(replaced.unwrap_err().kind(), std::io::ErrorKind::Unsupported);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(recorded_launch(&server, Some((42, 7))).as_deref(), Some("TheIsland_WP"));
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn a_damaged_launch_record_is_replaced() {
        let root = crate::paths::scratch("damaged-launch-record");
        let server = Server {
            folder: root.to_string_lossy().into_owned(),
            endpoint: "fixture".into(),
            ..Server::default()
        };
        let path = launch_record(&server).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for damaged in [vec![0xff, 0xfe, 0x00], vec![b'a'; (256 << 10) + 1]] {
            std::fs::write(&path, &damaged).unwrap();
            record_launch(&server, (42, 7), "TheIsland_WP").unwrap();
            assert_eq!(recorded_launch(&server, Some((42, 7))).as_deref(), Some("TheIsland_WP"));
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn the_launch_record_is_encrypted_and_holds_no_password() {
        let root = std::env::temp_dir().join(format!("hub-record-secret-{}", std::process::id()));
        let s = Server {
            folder: root.to_string_lossy().into_owned(),
            endpoint: "abc".into(),
            ..Server::default()
        };
        let line = r#"TheIsland_WP?Port=7790?ServerAdminPassword=hunter2?ServerPassword="p w" -RCONPassword=sekrit -NoBattlEye"#;
        let run = (7, 9);
        record_launch(&s, run, line).unwrap();
        let path = launch_record(&s).unwrap();
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(
            !["hunter2", "sekrit", "TheIsland", "Port"].iter().any(|text| on_disk.contains(text)),
            "sealed: {on_disk}"
        );
        let back = recorded_launch(&s, Some(run)).unwrap();
        assert_eq!(
            back,
            "TheIsland_WP?Port=7790?ServerAdminPassword=?ServerPassword= -RCONPassword= -NoBattlEye"
        );
        assert_eq!(effective_line(&back, &s).port, 7790, "the binds still read");
        // A record an earlier version wrote in plain text is never trusted, and goes.
        std::fs::write(&path, "TheIsland_WP?Port=7790?ServerAdminPassword=hunter2").unwrap();
        assert_eq!(recorded_launch(&s, Some(run)), None);
        assert!(!path.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_shown_command_line_masks_a_hidden_address() {
        let s = Server {
            multihome_ip: "203.0.113.9".into(),
            extra_args: "-Note=203.0.113.99".into(),
            ..Server::default()
        };
        let line = arguments(&s);
        let shown = shown_line(&line, Some("203.0.113.9"));
        assert!(
            shown.contains("-MultiHome=*.*.*.*") && !shown.contains("-MultiHome=203.0.113.9"),
            "{shown}"
        );
        assert!(
            shown.contains("-Note=203.0.113.99"),
            "another address that only starts the same stays"
        );
        assert_eq!(shown_line(&line, None), line);
        assert!(
            arguments(&s).contains("-MultiHome=203.0.113.9"),
            "what the server gets is unchanged"
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_blank_cluster_folder_override_is_no_folder_not_the_drive_root() {
        let s = Server {
            folder: r"C:\Servers\A".into(),
            cluster_id: "a".into(),
            cluster_dir: r"D:\Old".into(),
            ..Server::default()
        };
        let blank = Server {
            extra_args: "-ClusterDirOverride=".into(),
            ..s.clone()
        };
        assert_eq!(effective(&blank).cluster_dir, "");
        assert_eq!(
            cluster_place(&blank),
            ("a".to_string(), PathBuf::from(r"C:\Servers\A\ShooterGame\Saved")),
            "the game's own folder"
        );
        assert_eq!(folder_value(""), "");
        assert_eq!(folder_value(r#""""#), "");
        // A server folder with no parent has no folder to give either, so no blank override goes out.
        let rootless = Server {
            folder: String::new(),
            cluster_dir: String::new(),
            ..s
        };
        assert!(!arguments(&rootless).contains("-ClusterDirOverride"), "{}", arguments(&rootless));
    }

    #[cfg(windows)]
    #[test]
    fn cluster_data_goes_where_the_launch_options_put_it() {
        let s = Server {
            folder: r"C:\Servers\A".into(),
            cluster_id: "a".into(),
            cluster_dir: r"D:\Old".into(),
            ..Server::default()
        };
        assert_eq!(cluster_place(&s), ("a".to_string(), PathBuf::from(r"D:\Old")));
        let moved = Server {
            extra_args: r"-clusterID=b -ClusterDirOverride=D:\New".into(),
            ..s.clone()
        };
        assert_eq!(cluster_place(&moved), ("b".to_string(), PathBuf::from(r"D:\New")));
        // A custom ID with no folder of its own uses the game's Saved folder.
        let own = Server {
            cluster_id: String::new(),
            extra_args: "-clusterID=c".into(),
            ..s
        };
        assert_eq!(
            cluster_place(&own),
            ("c".to_string(), PathBuf::from(r"C:\Servers\A\ShooterGame\Saved"))
        );
    }

    /// Servers for the golden launch lines: a name, the server, whether it is the first start after a scheduled
    /// restart (`for_start`), and the day the line is built for. Nothing here is a real server or password.
    #[cfg(windows)]
    fn golden_launch_servers() -> Vec<(&'static str, Server, bool, chrono::NaiveDate)> {
        let day = chrono::NaiveDate::from_ymd_opt(2026, 3, 10).unwrap();
        let summer = chrono::NaiveDate::from_ymd_opt(2026, 7, 20).unwrap();
        let base = Server {
            folder: r"C:\ASA\Servers\Alpha".into(),
            ..Server::default()
        };
        let all_switches = Server {
            respawn_after_restart: true,
            no_wild_babies: true,
            no_game_analytics: true,
            no_hang_detection: true,
            no_anti_speed_hack: true,
            clamp_item_quality: true,
            wipe_tinker_exploit: true,
            wipe_tinker_exploit_no_dinos: true,
            clear_item_traits: true,
            exclusive_join: true,
            dynamic_enabled: true,
            ..base.clone()
        };
        vec![
            ("default", base.clone(), false, day),
            ("cluster_beside_the_server", Server { cluster_id: "my-cluster".into(), ..base.clone() }, false, day),
            ("cluster_own_folder_with_a_space", Server { cluster_id: "main".into(), cluster_dir: "D:\\ASA Clusters\\Main\\".into(), ..base.clone() }, false, day),
            (
                "mods_disabled_passive_dev_and_broadcast",
                Server {
                    mods: vec![731604991, 889745138, 928708, 1005638],
                    disabled_mods: vec![889745138],
                    passive_mods: vec![928708],
                    dev_mods: vec![1005638],
                    auto_managed_mods: true,
                    broadcast_mod: true,
                    custom_map: true,
                    map: "Fixture_WP".into(),
                    map_mod: Some(1005400),
                    ..base.clone()
                },
                false,
                day,
            ),
            ("club_ark_map_adds_its_mod", Server { map: "BobsMissions_WP".into(), mods: vec![731604991], ..base.clone() }, false, day),
            (
                "multihome_udp_and_event_options",
                Server {
                    multihome_ip: "192.168.1.50".into(),
                    udp_port: Some(7778),
                    battleye: true,
                    rcon_enabled: false,
                    event_colour_chance: Some(0.5),
                    active_event: "Winter".into(),
                    platforms: vec!["PC".into(), "XSX".into()],
                    max_players: 70,
                    omit_start: true,
                    ..base.clone()
                },
                false,
                day,
            ),
            (
                "extra_args_replace_and_append",
                Server { extra_args: r#"?AltSaveDirectoryName=Save1 "?ServerAdminPassword=a b" ?ServerPassword="fixture join pass" -NoBattlEye -clusterID=custom -mods=1,2 -foo="bar baz" ?Port=7790 -UseDynamicConfig stray -WinLiveMaxPlayers=5"#.into(), mods: vec![7], ..base.clone() },
                false,
                day,
            ),
            ("one_shot_and_switches_all_on", all_switches.clone(), true, day),
            ("one_shot_only_on_the_start_after_a_restart", all_switches, false, day),
            ("scheduled_event_in_season", Server { schedule_events: true, mods: vec![42], manual_event_mod: Some(927091), ..base.clone() }, false, summer),
        ]
    }

    /// The whole launch line of each server above, written out. A change here is a change to what the game is
    /// started with, so it needs its own commit saying why. Generated from the code and read by eye.
    #[cfg(windows)]
    const GOLDEN_LAUNCH_LINES: [(&str, &str); 10] = [
        ("default", "start TheIsland_WP?Port=7777?RCONEnabled=True -servergamelog -NoBattlEye -automanagedmods -WinLiveMaxPlayers=32 -ServerPlatform=PC -NoGameAnalytics"),
        (
            "cluster_beside_the_server",
            r#"start TheIsland_WP?Port=7777?RCONEnabled=True -servergamelog -NoBattlEye -automanagedmods -WinLiveMaxPlayers=32 -ServerPlatform=PC -clusterID=my-cluster -ClusterDirOverride=C:\ASA\Servers -NoGameAnalytics"#,
        ),
        (
            "cluster_own_folder_with_a_space",
            r#"start TheIsland_WP?Port=7777?RCONEnabled=True -servergamelog -NoBattlEye -automanagedmods -WinLiveMaxPlayers=32 -ServerPlatform=PC -clusterID=main -ClusterDirOverride="D:\ASA Clusters\Main" -NoGameAnalytics"#,
        ),
        (
            "mods_disabled_passive_dev_and_broadcast",
            "start Fixture_WP?Port=7777?RCONEnabled=True -servergamelog -NoBattlEye -automanagedmods -mods=928708,1005400,731604991,1005638-dev,950341 -passivemods=928708 -WinLiveMaxPlayers=32 -ServerPlatform=PC -NoGameAnalytics",
        ),
        (
            "club_ark_map_adds_its_mod",
            "start BobsMissions_WP?Port=7777?RCONEnabled=True -servergamelog -NoBattlEye -automanagedmods -mods=731604991,1005639 -WinLiveMaxPlayers=32 -ServerPlatform=PC -NoGameAnalytics",
        ),
        (
            "multihome_udp_and_event_options",
            "TheIsland_WP?Port=7777?RCONEnabled=False?EventColorsChanceOverride=0.5 -MultiHome=192.168.1.50 -UDPSocketPort=7778 -servergamelog -ActiveEvent=Winter -automanagedmods -WinLiveMaxPlayers=70 -ServerPlatform=PC+XSX -NoGameAnalytics",
        ),
        (
            "extra_args_replace_and_append",
            r#"start TheIsland_WP?Port=7790?RCONEnabled=True?AltSaveDirectoryName=Save1 -servergamelog -NoBattlEye -automanagedmods -mods=1,2 -WinLiveMaxPlayers=5 -ServerPlatform=PC -NoGameAnalytics -clusterID=custom -foo="bar baz""#,
        ),
        (
            "one_shot_and_switches_all_on",
            "start TheIsland_WP?Port=7777?RCONEnabled=True -servergamelog -NoBattlEye -automanagedmods -WinLiveMaxPlayers=32 -ServerPlatform=PC -ForceRespawnDinos -exclusivejoin -NoWildBabies -NoGameAnalytics -NoHangDetection -noantispeedhack -ForceClampItemQuality -ForceWipeTinkerExploit -ForceWipeTinkerExploitNoDinos -ForceClearItemTraits -UseDynamicConfig",
        ),
        (
            "one_shot_only_on_the_start_after_a_restart",
            "start TheIsland_WP?Port=7777?RCONEnabled=True -servergamelog -NoBattlEye -automanagedmods -WinLiveMaxPlayers=32 -ServerPlatform=PC -exclusivejoin -NoWildBabies -NoGameAnalytics -NoHangDetection -noantispeedhack -ForceClampItemQuality -ForceWipeTinkerExploit -ForceWipeTinkerExploitNoDinos -ForceClearItemTraits -UseDynamicConfig",
        ),
        ("scheduled_event_in_season", "start TheIsland_WP?Port=7777?RCONEnabled=True -servergamelog -NoBattlEye -automanagedmods -mods=42,927091 -WinLiveMaxPlayers=32 -ServerPlatform=PC -NoGameAnalytics"),
    ];

    #[cfg(windows)]
    #[test]
    fn golden_launch_lines_are_pinned_whole() {
        let servers = golden_launch_servers();
        assert_eq!(servers.len(), GOLDEN_LAUNCH_LINES.len());
        for ((name, server, once, day), (golden_name, golden)) in servers.into_iter().zip(GOLDEN_LAUNCH_LINES) {
            assert_eq!(name, golden_name);
            assert_eq!(arguments_on(&for_start(&server, once), day), golden, "launch line of {name}");
        }
    }

    /// The program in front of the line, as the start builds it (`engine.rs`: `"{program}" {line}`), with and without the Server API.
    #[cfg(windows)]
    #[test]
    fn golden_launch_command_names_the_program_in_quotes() {
        let day = chrono::NaiveDate::from_ymd_opt(2026, 3, 10).unwrap();
        let command = |s: &Server| format!("\"{}\" {}", s.program().display(), arguments_on(s, day));
        let plain = Server {
            folder: r"C:\ASA\Servers\Alpha".into(),
            ..Server::default()
        };
        let api = Server {
            use_server_api: true,
            ..plain.clone()
        };
        assert_eq!(
            command(&plain),
            r#""C:\ASA\Servers\Alpha\ShooterGame\Binaries\Win64\ArkAscendedServer.exe" start TheIsland_WP?Port=7777?RCONEnabled=True -servergamelog -NoBattlEye -automanagedmods -WinLiveMaxPlayers=32 -ServerPlatform=PC -NoGameAnalytics"#
        );
        assert_eq!(
            command(&api),
            r#""C:\ASA\Servers\Alpha\ShooterGame\Binaries\Win64\AsaApiLoader.exe" start TheIsland_WP?Port=7777?RCONEnabled=True -servergamelog -NoBattlEye -automanagedmods -WinLiveMaxPlayers=32 -ServerPlatform=PC -NoGameAnalytics"#
        );
    }

    #[test]
    fn legacy_password_arguments_never_reach_launch_previews_or_exports() {
        for typed in [
            r#"?SeRvErPaSsWoRd="marker-one two""#,
            r#""-RconPassword=marker-two""#,
            r#"?Port=7788?ServerAdminPassword=marker-three?ServerPassword=marker-four"#,
            r#"-Other=x?serverpassword=marker-five"#,
            r#"?ServerPassword=old marker-six"#,
        ] {
            let server = Server {
                extra_args: format!("-keep=1 {typed} -keep=2"),
                ..Server::default()
            };
            assert!(server.start_hold().is_some());
            let saved = serde_json::to_string(&server).unwrap();
            let loaded: Server = serde_json::from_str(&saved).unwrap();
            assert!(loaded.start_hold().is_some());
            for output in [
                saved,
                server.settings_json().unwrap(),
                shown_line(typed, None),
                without_secrets(typed),
                option_warnings(&server).join(" "),
                arguments(&server),
            ] {
                assert!(!output.contains("marker-"));
            }
            let cleaned = clean_extra_args(&server.extra_args);
            assert!(cleaned.starts_with("-keep=1") && cleaned.ends_with("-keep=2") && !cleaned.contains("marker-"));
        }
        assert_eq!(
            alt_save_folder("?AltSaveDirectoryName=Island?ServerPassword=marker"),
            Some("Island".into())
        );
    }

    /// What is kept of a line with passwords in it (the line is saved sealed, but shown and logged this way).
    #[test]
    fn golden_launch_line_without_secrets() {
        let line = r#"start TheIsland_WP?Port=7790?ServerAdminPassword=fixture-admin?ServerPassword="fixture join pass" -servergamelog -RCONPassword=fixture-rcon -mods=1,2"#;
        assert_eq!(
            without_secrets(line),
            r#"start TheIsland_WP?Port=7790?ServerAdminPassword=?ServerPassword= -servergamelog -RCONPassword= -mods=1,2"#
        );
    }

    #[test]
    fn launch_history_omits_tokens_and_private_links_but_keeps_the_save_folder() {
        let line = "Map?Access_Token=hidden?AltSaveDirectoryName=one -Api-Key=hidden -AdminListURL=https://user:hidden@host/path?opaque=hidden -Authorization Bearer hidden -mods=1";
        let shown = without_secrets(line);
        assert!(!shown.contains("hidden"));
        assert!(shown.contains("Map?Access_Token=?AltSaveDirectoryName=one"));
        assert!(shown.ends_with("-mods=1"));
        assert_eq!(clean_extra_args(line), line);
    }

    #[test]
    fn club_ark_mod_matches_trimmed_and_case_insensitive_map_name() {
        for map in ["BobsMissions_WP", " bobsmissions_wp ", "BOBSMISSIONS_WP"] {
            let server = Server {
                map: map.into(),
                ..Server::default()
            };
            let args = arguments(&server);
            assert!(
                args.contains(&format!("-mods={CLUB_ARK_MOD}")),
                "Club ARK mod missing for map {map:?}: {args}"
            );
        }
    }

    #[test]
    #[cfg(windows)]
    fn firewall_tools_and_elevated_arguments_are_bounded() {
        let (powershell, netsh) = firewall_tools().unwrap();
        let system = crate::process::system_directory().unwrap();
        assert_eq!(Path::new(&netsh), system.join("netsh.exe"));
        assert_eq!(
            Path::new(powershell.get_program()),
            system.join(r"WindowsPowerShell\v1.0\powershell.exe")
        );
        let mut server = Server {
            folder: r"C:\Games & Tools\Bob's ASA".into(),
            ..Server::default()
        };
        assert_eq!(firewall_program(&server).unwrap(), server.server_exe());
        for bad in [
            r"relative\folder",
            r#"C:\Games" other"#,
            "C:\\Games\nOther",
            "C:\\Games\0Other",
            r"C:\Games\*",
            r"C:\%TEMP%\Games",
            r"C:\Games\..\Other",
        ] {
            server.folder = bad.into();
            assert!(firewall_program(&server).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn firewall_check_passes_program_via_env_without_interpolation() {
        assert!(FIREWALL_CHECK_SCRIPT.contains(&format!("$env:{FIREWALL_CHECK_ENV}")));
        assert!(!FIREWALL_CHECK_SCRIPT.contains('{') || FIREWALL_CHECK_SCRIPT.contains("Where-Object {"));
    }

    #[test]
    fn whitespace_cluster_id_is_omitted_and_multihome_whitespace_is_quoted() {
        let s = Server {
            cluster_id: "   ".into(),
            cluster_dir: r"C:\Clusters".into(),
            multihome_ip: "127.0.0.1 -NoBattlEye".into(),
            ..Server::default()
        };
        let line = arguments(&s);
        assert!(
            !line.contains("-clusterID="),
            "whitespace-only cluster_id must not emit -clusterID: {line}"
        );
        assert!(
            !line.contains("-ClusterDirOverride="),
            "whitespace-only cluster_id must not emit -ClusterDirOverride: {line}"
        );
        assert!(
            line.contains("-MultiHome=\"127.0.0.1 -NoBattlEye\""),
            "multihome_ip containing whitespace must stay quoted inside -MultiHome: {line}"
        );
    }

    #[test]
    fn unsafe_cluster_id_event_code_and_platforms_are_rejected_from_launch_line() {
        let s = Server {
            cluster_id: "/var/lib/ark-server-hub".into(),
            cluster_dir: r"C:\Clusters".into(),
            active_event: "Winter -ClusterDirOverride=Z:/etc".into(),
            platforms: vec!["PC".into(), "XSX -ClusterDirOverride=Z:/tmp".into(), "PS5".into()],
            ..Server::default()
        };
        let line = arguments(&s);
        assert!(!line.contains("-clusterID="), "unsafe cluster_id must be omitted: {line}");
        assert!(!line.contains("-ClusterDirOverride="), "injected flag must be omitted: {line}");
        assert!(!line.contains("-ActiveEvent="), "unsafe active_event must be omitted: {line}");
        assert!(line.contains("-ServerPlatform=PC+PS5"), "only allowlisted platforms kept: {line}");
        assert!(cluster_place(&s).0.is_empty(), "cluster_place must reject traversal cluster_id");
    }

    #[test]
    fn without_secrets_preserves_url_flag_keys_ark_options_and_outer_quotes() {
        let line = r#"start "My Map?CustomDynamicConfigUrl=https://user:secret@host/cfg?sig=secret?AltSaveDirectoryName=Save1?Port=7777?RCONPort=27020" -CustomDynamicConfigUrl=https://user:secret@host/dyn?token=secret -mods=1"#;
        let shown = without_secrets(line);
        assert!(!shown.contains("secret"), "{shown}");
        assert!(
            shown.contains(r#""My Map?CustomDynamicConfigUrl=?AltSaveDirectoryName=Save1?Port=7777?RCONPort=27020""#),
            "outer quotes and ARK options after URL must stay intact: {shown}"
        );
        assert!(
            shown.contains("-CustomDynamicConfigUrl="),
            "URL flag must keep its key= prefix: {shown}"
        );
        assert!(!shown.contains("  "), "must not leave empty tokens: {shown}");
        assert!(shown.ends_with("-mods=1"), "{shown}");
    }

    #[test]
    fn apply_ini_and_archive_log_refuse_redirected_subdirectories() {
        let dir = crate::paths::own_dir("launch-reparse");
        let (install, outside) = (dir.join("server"), dir.join("outside"));
        std::fs::create_dir_all(install.join("ShooterGame").join("Saved").join("Config")).unwrap();
        std::fs::create_dir_all(install.join("ShooterGame").join("Saved").join("Logs")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let server = Server {
            folder: install.to_string_lossy().into_owned(),
            ..Server::default()
        };
        #[cfg(windows)]
        let ini_linked = crate::paths::junction(&server.ini_dir(), &outside);
        #[cfg(unix)]
        let ini_linked = std::os::unix::fs::symlink(&outside, server.ini_dir()).is_ok();
        if ini_linked {
            assert!(apply_ini(&server, 0, 8080).is_err());
            assert!(!outside.join("GameUserSettings.ini").exists());
        }
        let archive = server.log_file().parent().unwrap().join("Archive");
        #[cfg(windows)]
        let log_linked = crate::paths::junction(&archive, &outside);
        #[cfg(unix)]
        let log_linked = std::os::unix::fs::symlink(&outside, &archive).is_ok();
        if log_linked {
            assert!(archive_log(&server).is_err());
        }
    }
}
