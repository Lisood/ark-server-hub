//! Brings in ASADedicatedManager's settings. It lists its servers in `%APPDATA%\ASADedicatedManager\profils.json`
//! and keeps each server's choices in `<install>\Profile\serverProfil.json` and its mods in
//! `<install>\Profile\modInfos.json`. Its web page settings are in `config.json`.
//! Anything missing, or in a form this app can't use, stays as it is.
use crate::arkasm_db::number;
use crate::config::{Config, Server};
use serde_json::Value;
use std::path::{Path, PathBuf};

const MAX_FILE: u64 = 16 * 1024 * 1024;
/// More mods than any server runs; a hand-edited file could list millions.
const MAX_MODS: usize = 1000;
/// ASA's platform codes, which "ALL" in the original stands for.
const ALL_PLATFORMS: [&str; 4] = ["PC", "PS5", "XSX", "WINGDK"];
/// The original's priority names, then the position in `process::PRIORITY_NAMES`.
/// RealTime is left out, as it can freeze the PC.
const PRIORITIES: [(&str, u8); 5] = [("Normal", 0), ("AboveNormal", 1), ("High", 2), ("BelowNormal", 4), ("Idle", 5)];
/// Launch switches the original turns on by name that this app has no setting for, so they go into the custom arguments.
const SWITCHES: [(&str, &str); 30] = [
    ("ForceAllowCaveFlyers", "-ForceAllowCaveFlyers"),
    ("UseOldconsole", "-OldConsole"),
    ("EnableNoTransferFromFiltering", "-NoTransferFromFiltering"),
    ("Disablenoundermeshchecking", "-noundermeshchecking"),
    ("Disablenoundermeshkilling", "-noundermeshkilling"),
    ("servergamelogincludetribelogs", "-servergamelogincludetribelogs"),
    ("ServerRCONOutputTribeLogs", "-ServerRCONOutputTribeLogs"),
    ("NoAI", "-NoAI"),
    ("NoDinos", "-NoDinos"),
    ("NoDinosExceptForcedSpawn", "-NoDinosExceptForcedSpawn"),
    ("NoDinosExceptStreamingSpawn", "-NoDinosExceptStreamingSpawn"),
    ("NoDinosExceptManualSpawn", "-NoDinosExceptManualSpawn"),
    ("NoDinosExceptWaterSpawn", "-NoDinosExceptWaterSpawn"),
    ("onethread", "-onethread"),
    ("forceuseperfthreads", "-forceuseperfthreads"),
    ("noperfthreads", "-noperfthreads"),
    ("nosound", "-nosound"),
    ("disabledinonetrangescaling", "-disabledinonetrangescaling"),
    ("UnstasisDinoObstruction", "-UnstasisDinoObstructionCheck"),
    ("AlwaysTickDedicatedSkeletalMeshes", "-AlwaysTickDedicatedSkeletalMeshes"),
    ("AutoDestroyStructures", "-AutoDestroyStructures"),
    ("StasisKeepControllers", "-StasisKeepControllers"),
    ("disableCharacterTracker", "-disableCharacterTracker"),
    ("UseServerNetSpeedCheck", "-UseServerNetSpeedCheck"),
    ("ignoredupeditems", "-ignoredupeditems"),
    ("PrideColors", "-PrideColors"),
    ("OlympicColors", "-OlympicColors"),
    ("HalloweenColors", "-HalloweenColors"),
    ("DoCustomCosmeticValidation", "-DoCustomCosmeticValidation"),
    ("BackupTransferPlayerDatas", "-BackupTransferPlayerDatas"),
];

/// Where ASADedicatedManager keeps its own settings on this PC.
pub fn home() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    std::env::var_os("APPDATA").map(|dir| PathBuf::from(dir).join("ASADedicatedManager"))
}

/// A JSON file, or nothing when it is missing, too large or damaged.
fn json(path: &Path) -> Option<Value> {
    std::fs::metadata(path).ok().filter(|m| m.is_file() && m.len() <= MAX_FILE)?;
    let text = crate::ini::read_text(path).ok()?;
    serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
}

/// Why `profils.json` can't be used, when it is there but isn't a list: damaged, too large or held by another program.
pub fn problem(home: &Path) -> Option<&'static str> {
    let file = home.join("profils.json");
    (file.is_file() && !json(&file).is_some_and(|list| list.is_array()))
        .then_some("ASADedicatedManager's profils.json is damaged, too large or in use by another program, so nothing was changed.")
}

/// Preserve manager order. Report aliases separately from missing install folders.
pub(crate) fn listed(list: Option<&Value>, skipped: &mut Vec<String>) -> (Vec<(String, PathBuf)>, usize, Vec<String>) {
    let mut found: Vec<(String, PathBuf)> = Vec::new();
    let mut left_out = 0;
    let mut unmapped = Vec::new();
    for profile in list.and_then(Value::as_array).map_or(&[][..], Vec::as_slice) {
        let label = profile["Name"].as_str().unwrap_or("Unnamed profile");
        if let Some(raw) = profile["ServerPath"]
            .as_str()
            .filter(|path| crate::import::foreign_path(Path::new(path.trim())))
        {
            unmapped.push(format!("ServerPath: {raw}"));
            skipped.push(format!("{label} — folder unavailable on this host"));
            left_out += 1;
            continue;
        }
        let Some(folder) = profile["ServerPath"]
            .as_str()
            .map(str::trim)
            .map(|f| match f.trim_end_matches(['\\', '/']) {
                // A drive's root keeps its slash, since "C:" alone means the drive's current folder.
                t if t.ends_with(':') => f,
                t => t,
            })
            .filter(|f| crate::arkasm_db::is_local(f))
        else {
            skipped.push(format!("{label} — folder unavailable on this host"));
            left_out += 1;
            continue;
        };
        let folder = PathBuf::from(folder);
        if !folder.is_dir() {
            skipped.push(format!("{label} — folder unavailable on this host"));
            left_out += 1;
            continue;
        }
        if let Some((first, _)) = found.iter().find(|(_, f)| crate::engine::same_folder(f, &folder)) {
            skipped.push(format!("{label} — same folder as {first}"));
            continue;
        }
        let name = profile["Name"]
            .as_str()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_string);
        let name = name
            .or_else(|| folder.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_else(|| "Server".into());
        found.push((name, folder));
    }
    (found, left_out, unmapped)
}

/// The defaults ASA Dedicated Manager keeps for missing keys. Only switches that default to on are listed.
fn profile_defaults() -> Value {
    serde_json::json!({
        "MapFile": "TheIsland_WP.ark", "ServerPort": "7777", "RCONPort": "27020", "MaxPlayers": "70", "ServerPlatform": "ALL",
        "SelectedCpuPriority": "Normal", "Culturelang": "en", "GBUsage": "0", "DestroyDinosInterval": 60,
        "BackupInterval": "10", "BackupFilesToKeep": 50, "BackupPlayerProfileFilesToKeep": 10, "EnableBackup": true,
        "EnableBackupPlayerProfile": true, "ConfigBackupIntervalMinutes": 60, "ConfigBackupsToKeep": 10,
        "ServerStartupTimeoutMinutes": 10, "ZombieDetectionEnabled": true, "AdvancedRestartWarnTimes": "30,15,10,5,4,3,2,1",
    })
}

/// The file's settings over the original's defaults. A null counts as missing.
fn with_defaults(file: &Value) -> Value {
    let mut merged = profile_defaults();
    if let (Some(base), Some(file)) = (merged.as_object_mut(), file.as_object()) {
        for (key, value) in file.iter().filter(|(_, v)| !v.is_null()) {
            base.insert(key.clone(), value.clone());
        }
    }
    merged
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn unmapped_install_paths(folder: &Path) -> Vec<String> {
    let Some(profile) = json(&folder.join("Profile").join("serverProfil.json")) else {
        return Vec::new();
    };
    unmapped_profile(&profile)
}
pub(crate) fn unmapped_profile(profile: &Value) -> Vec<String> {
    [
        (
            "ClutserPath",
            on(profile, "EnableCluster") && on(profile, "EnableClusterCustomPath"),
        ),
        ("CutomMapPath", on(profile, "CutomMapActivated")),
        ("BackupPath", on(profile, "EnableBackup")),
    ]
    .into_iter()
    .filter_map(|(key, used)| {
        let raw = profile[key].as_str()?;
        (used && crate::import::foreign_path(Path::new(raw.trim()))).then(|| format!("{key}: {raw}"))
    })
    .collect()
}

pub(crate) fn apply_install(server: &mut Server, file: &Value) {
    let settings = with_defaults(file);
    // A map or player count picked in the wizard stays when the file doesn't name one.
    let (map, custom_map, players) = (server.map.clone(), server.custom_map, server.max_players);
    apply_profile(server, &settings);
    if file["MapFile"].is_null() {
        (server.map, server.custom_map) = (map, custom_map);
    }
    if file["MaxPlayers"].is_null() {
        server.max_players = players;
    }
}

fn on(settings: &Value, key: &str) -> bool {
    settings[key].as_bool() == Some(true)
}

/// Text that goes onto the command line: no spaces, quotes or control characters.
fn plain(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty() && t.len() <= 200 && !t.chars().any(|c| c.is_whitespace() || c.is_control() || c == '"'))
}

/// One server's `serverProfil.json`, as the original manager uses it at launch.
pub fn apply_profile(server: &mut Server, settings: &Value) {
    // The original keeps the save file, such as "TheIsland_WP.ark", and starts the map named after it.
    if let Some(map) = settings["MapFile"]
        .as_str()
        .map(|m| m.trim().trim_end_matches(".ark"))
        .filter(|m| !m.is_empty() && m.len() <= 64 && m.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
    {
        map.clone_into(&mut server.map);
        server.custom_map = !crate::import::MAPS.contains(&map);
        server.map_mod = None;
    }
    // Its own port boxes are used only with "override ini ports".
    if on(settings, "OverrideIniPorts") {
        if let Some(port) = number::<u16>(&settings["ServerPort"], 1024..=u64::from(u16::MAX)) {
            server.port = port;
        }
        // The console is TCP and the game UDP, so it may share the game port's number.
        if let Some(port) = number::<u16>(&settings["RCONPort"], 1024..=u64::from(u16::MAX)) {
            server.rcon_port = port;
        }
    }
    server.udp_port = number::<u16>(&settings["UDPSocketPort"], 1024..=u64::from(u16::MAX)).or(server.udp_port);
    if let Some(players) = number(&settings["MaxPlayers"], 1..=255) {
        server.max_players = players;
    }
    // Its BattlEye box is "No BattlEye": ticked adds -NoBattlEye.
    server.battleye = !on(settings, "BattlEye");
    if on(settings, "MultiHome") {
        if let Some(ip) = settings["MultiHomeIp"]
            .as_str()
            .map(str::trim)
            .filter(|ip| ip.parse::<std::net::IpAddr>().is_ok())
        {
            ip.clone_into(&mut server.multihome_ip);
        }
    }
    if let Some(platform) = settings["ServerPlatform"].as_str().map(str::trim) {
        if platform.eq_ignore_ascii_case("ALL") {
            server.platforms = ALL_PLATFORMS.iter().map(|p| (*p).to_string()).collect();
        } else if platform.eq_ignore_ascii_case("PC") {
            server.platforms = vec!["PC".into()];
        }
    }
    if on(settings, "EnableCluster") {
        if let Some(id) = plain(&settings["ClutserId"]) {
            id.clone_into(&mut server.cluster_id);
        }
        if on(settings, "EnableClusterCustomPath") {
            if let Some(dir) = settings["ClutserPath"]
                .as_str()
                .map(str::trim)
                .filter(|d| crate::import::check_host_path(Path::new(d)).is_ok() && !d.chars().any(|c| c.is_control() || c == '"'))
            {
                dir.clone_into(&mut server.cluster_dir);
            }
        }
    }
    for (key, field) in [
        ("RespawnDinos", &mut server.force_respawn_dinos),
        ("NoWildBabies", &mut server.no_wild_babies),
        ("NoHangDetection", &mut server.no_hang_detection),
        ("NoAntiSpeedHack", &mut server.no_anti_speed_hack),
        ("ForceClampItemQuality", &mut server.clamp_item_quality),
        ("ForceWipeTinkerExploit", &mut server.wipe_tinker_exploit),
        ("ForceWipeTinkerExploitNoDinos", &mut server.wipe_tinker_exploit_no_dinos),
        ("ForceClearItemTraits", &mut server.clear_item_traits),
        ("exclusivejoin", &mut server.exclusive_join),
        ("EnableAPI", &mut server.use_server_api),
        ("AutoStartServer", &mut server.auto_start),
        ("AutoUpdate", &mut server.auto_update),
        ("CleanModsOnLaunch", &mut server.clean_mods_on_start),
        ("UsePelayoriAdvancedMessagesAscended", &mut server.advanced_messages),
        ("DynamicConfig", &mut server.dynamic_enabled),
        ("EnableDestroyWildDinos", &mut server.dino_wipe),
        ("AutoStartConfigBackupTimer", &mut server.settings_backup),
        ("EnableBackupPlayerProfile", &mut server.player_backup),
    ] {
        // The defaults hold every switch the original starts with on, so a missing one is off.
        *field = on(settings, key);
    }
    apply_switches(server, settings);
    apply_care(server, settings);
    apply_schedule(server, settings);
}

/// Options this app writes from its own settings. The original's typed command line can't replace them,
/// since the import has already set them from its boxes, and a stale copy would win at launch.
/// The original writes its port settings as -port=, -RCONEnabled and -RCONPort=.
/// The switches this app writes from its own boxes are in the list too, so a typed copy can't contradict them.
const RESERVED: &[&str] = &[
    "-nohangdetection",
    "-noantispeedhack",
    "-forcerespawndinos",
    "-exclusivejoin",
    "-nowildbabies",
    "-forceclampitemquality",
    "-forcewipetinkerexploit",
    "-forcewipetinkerexploitnodinos",
    "-forceclearitemtraits",
    "-nogameanalytics",
    "-port",
    "-rconenabled",
    "-rconport",
    "-mods",
    "-passivemods",
    "-clusterid",
    "-clusterdiroverride",
    "-multihome",
    "-udpsocketport",
    "-serverplatform",
    "-winlivemaxplayers",
    "-nobattleye",
    "-activeevent",
    "-automanagedmods",
    "-usedynamicconfig",
    "?port",
    "?rconenabled",
    "?rconport",
    "?eventcolorschanceoverride",
    "?maxplayers",
    "?sessionname",
    "?serveradminpassword",
    "?serverpassword",
];

/// Switches and typed options with no setting here go into the custom arguments, once each.
pub fn apply_switches(server: &mut Server, settings: &Value) {
    let mut extra: Vec<String> = crate::launch::split_args(&server.extra_args);
    let mut add = |arg: String| {
        let key = arg.split('=').next().unwrap_or(&arg).to_ascii_lowercase();
        if !extra.iter().any(|e| e.split('=').next().unwrap_or(e).eq_ignore_ascii_case(&key)) {
            extra.push(arg);
        }
    };
    for (key, switch) in SWITCHES {
        if on(settings, key) {
            add(switch.to_string());
        }
    }
    if on(settings, "logPrintCosmeticCRC") {
        add("-log".into());
        add("-PrintCosmeticCRC".into());
    }
    if on(settings, "Culture") {
        if let Some(culture) = plain(&settings["Culturelang"]) {
            add(format!("-culture={culture}"));
        }
    }
    // Its memory box is the game's own switch, added when it isn't 0.
    if let Some(gb) = number::<u32>(&settings["GBUsage"], 1..=1024) {
        add(format!("-GBUsageToForceRestart={gb}"));
    }
    // A custom map's save folder is the last part of its path under ShooterGame\Saved, sent as ?AltSaveDirectoryName=.
    if on(settings, "CutomMapActivated") {
        if let Some(name) = settings["CutomMapPath"]
            .as_str()
            // ASADM writes Windows paths, so both separators split it on any system, as Path does on Windows.
            .and_then(|p| p.trim().trim_end_matches(['\\', '/']).rsplit(['\\', '/']).next())
            .filter(|n| !matches!(*n, "" | "." | "..") && !n.contains([':', '?']) && plain(&Value::from(*n)).is_some())
        {
            add(format!("?AltSaveDirectoryName={name}"));
        }
    }
    if on(settings, "ServerIp") {
        if let Some(ip) = settings["ServerIpstring"]
            .as_str()
            .map(str::trim)
            .filter(|ip| ip.parse::<std::net::IpAddr>().is_ok())
        {
            add(format!("-ServerIP={ip}"));
        }
    }
    // Its own command line box holds map options such as "?ServerPVE=true", added straight after the session name.
    for typed in crate::launch::split_args(settings["CustomCommand"].as_str().unwrap_or_default()) {
        // An unclosed quote would swallow every option after it on the command line.
        if typed.chars().any(char::is_control) || typed.matches('"').count() % 2 == 1 {
            continue;
        }
        let free = |arg: &str| {
            !RESERVED
                .iter()
                .any(|r| arg.split('=').next().unwrap_or(arg).eq_ignore_ascii_case(r))
        };
        if typed.starts_with('-') {
            if free(&typed) {
                add(typed);
            }
        } else if typed.starts_with('?') {
            for option in typed
                .split('?')
                .filter(|o| !o.is_empty())
                .map(|o| format!("?{o}"))
                .filter(|o| free(o))
            {
                add(option);
            }
        }
    }
    server.extra_args = extra.join(" ");
}

/// CPU, backups, crash watch and memory restarts.
fn apply_care(server: &mut Server, settings: &Value) {
    if let Some((_, level)) = settings["SelectedCpuPriority"]
        .as_str()
        .and_then(|name| PRIORITIES.iter().find(|(known, _)| name.trim().eq_ignore_ascii_case(known)))
    {
        server.priority = *level;
    }
    // Cores are named "Core1CheckBox" and up, ticked unless saved otherwise.
    if on(settings, "EnableAffinity") {
        if let Some(cores) = settings["CpuCoreStates"].as_object() {
            let count = std::thread::available_parallelism().map_or(64, |n| n.get()).min(64);
            let off = |i: usize| cores.get(&format!("Core{}CheckBox", i + 1)).and_then(Value::as_bool) == Some(false);
            let mask = (0..count).filter(|i| !off(*i)).fold(0u64, |mask, i| mask | 1 << i);
            // None ticked would stop the server running at all, and all ticked is the same as no limit.
            if mask != 0 && (0..count).any(off) {
                server.cpu_mask = mask;
                server.cpu_extra.clear();
            }
        }
    }
    if let Some(minutes) = number(&settings["DestroyDinosInterval"], 1..=u64::from(crate::schedule::DINO_WIPE_MOST)) {
        server.dino_wipe_minutes = minutes;
    }
    server.startup_timeout_minutes = if on(settings, "ZombieDetectionEnabled") {
        number(&settings["ServerStartupTimeoutMinutes"], 1..=240).unwrap_or(server.startup_timeout_minutes)
    } else {
        0
    };
    // Its 10 minute default is shorter than this app allows, so it becomes the shortest allowed.
    if let Some(minutes) = number::<u32>(&settings["BackupInterval"], 1..=100_000) {
        server.backup_minutes = minutes.clamp(15, server.longest_backup_period());
    }
    if let Some(count) = number(&settings["BackupFilesToKeep"], 1..=1000) {
        server.max_backups = count;
    }
    if on(settings, "EnableBackup") {
        if let Some(dir) = settings["BackupPath"]
            .as_str()
            .map(str::trim)
            .filter(|d| crate::import::check_host_path(Path::new(d)).is_ok() && !d.chars().any(char::is_control))
        {
            dir.clone_into(&mut server.backup_dir);
        }
    }
    let range = |r: &std::ops::RangeInclusive<u32>| u64::from(*r.start())..=u64::from(*r.end());
    if let Some(minutes) = number(&settings["ConfigBackupIntervalMinutes"], range(&crate::backup::SETTINGS_MINUTES)) {
        server.settings_backup_minutes = minutes;
    }
    if let Some(count) = number(&settings["ConfigBackupsToKeep"], range(&crate::backup::SETTINGS_KEEP)) {
        server.settings_backup_keep = count;
    }
    if let Some(count) = number(&settings["BackupPlayerProfileFilesToKeep"], range(&crate::backup::PLAYER_KEEP)) {
        server.player_backup_keep = count;
    }
}

/// The weekly restart: a time of day on ticked days, restarting
/// only when "restart after shutdown" is ticked too.
fn apply_schedule(server: &mut Server, settings: &Value) {
    let warnings = settings["AdvancedRestartWarnTimes"].as_str().map(str::trim).unwrap_or_default();
    if !crate::schedule::warning_marks(warnings).is_empty() {
        warnings.clone_into(&mut server.warning_times);
    }
    if !(on(settings, "ShutdownServer") && on(settings, "RestartAfterShutdown")) {
        return;
    }
    let time = settings["AdvancedShutdownTime"].as_str().and_then(|t| {
        let mut parts = t.trim().split(':');
        let (hour, minute): (u32, u32) = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
        (hour < 24 && minute < 60).then(|| format!("{hour:02}:{minute:02}"))
    });
    // Its days run from Sunday, and this app's day bits start at Monday.
    let days = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"]
        .iter()
        .enumerate()
        .filter(|(_, day)| on(settings, day))
        .fold(0, |mask, (i, _)| mask | crate::schedule::wipe_day_bit(i as u8));
    if let (Some(time), true) = (time, days != 0) {
        server.restart_enabled = true;
        server.restart_time = time;
        server.restarts_per_day = 1;
        // One evenly spaced time a day is the one time given; the manual list is empty on a new profile and would never fire.
        server.auto_times = true;
        server.restart_days = days;
        server.restart_update = on(settings, "PerformUpdate");
    }
}

/// `modInfos.json`, in its order: ticked mods load, a dev one as "<id>-dev",
/// and every passive mod is named in -passivemods.
/// This app keeps a passive mod in its mod list too, so an unticked passive one is added.
pub fn apply_mods(server: &mut Server, mods: &Value) {
    for entry in mods
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .filter(|m| on(m, "IsSelected") || on(m, "IsPassiveMod"))
        .take(MAX_MODS)
    {
        let Some(id) = number::<u64>(&entry["ProjectId"], 1..=u64::MAX) else {
            continue;
        };
        server.add_mod(id);
        if let Some(name) = entry["ModName"].as_str().map(str::trim).filter(|n| !n.is_empty()) {
            server.mod_names.insert(id, name.to_string());
        }
        if on(entry, "IsPassiveMod") && !server.passive_mods.contains(&id) {
            server.passive_mods.push(id);
        }
        if on(entry, "IsSelected") && on(entry, "IsDevMod") && !server.dev_mods.contains(&id) {
            server.dev_mods.push(id);
        }
    }
}

/// The app-wide settings: the web page port and the first Discord bot named by a server.
/// Its "listen on the network" box isn't taken: opening the web page to the network stays a choice made here.
pub(crate) fn apply_app<'a>(config: &mut Config, web: Option<&Value>, profiles: impl Iterator<Item = &'a Value>) {
    if let Some(web) = web {
        // Browsers refuse ports 6000 to 6063, and the web page cannot share the live settings or a server TCP port.
        if let Some(port) = number::<u16>(&web["Port"], 1024..=u64::from(u16::MAX))
            .filter(|p| !(6000..=6063).contains(p) && *p != config.dynamic_port && !config.server_uses_port(*p))
        {
            config.web_port = port;
        }
    }
    if !config.discord_token.trim().is_empty() {
        return;
    }
    for profile in profiles {
        if let Some(token) = plain(&profile["DiscordBotToken"]) {
            token.clone_into(&mut config.discord_token);
            if let Some(channel) = profile["discordChannelId"]
                .as_str()
                .map(str::trim)
                .filter(|c| !c.is_empty() && c.chars().all(|c| c.is_ascii_digit()))
            {
                if config.status_channel.trim().is_empty() {
                    channel.clone_into(&mut config.status_channel);
                }
            }
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(target_os = "linux")]
    #[test]
    fn server_import_maps_the_backup_path() {
        let dir = crate::paths::TestDir::new("asadm-backup-path");
        std::fs::create_dir_all(dir.join("Profile")).unwrap();
        let profile = json!({"EnableBackup": true, "BackupPath": r"C:\Backups"});
        std::fs::write(dir.join("Profile").join("serverProfil.json"), profile.to_string()).unwrap();
        assert_eq!(unmapped_install_paths(&dir), [r"BackupPath: C:\Backups"]);
        let mut server = Server::default();
        apply_profile(&mut server, &json!({"EnableBackup": true, "BackupPath": r"/srv/Ark\Backups"}));
        assert_eq!(server.backup_dir, Server::default().backup_dir);
    }

    #[test]
    fn a_profile_becomes_this_apps_settings() {
        let mut server = Server::default();
        let profile = json!({
            "MapFile": "Ragnarok_WP.ark", "OverrideIniPorts": true, "ServerPort": "7790", "RCONPort": "27030", "MaxPlayers": "50", "BattlEye": true,
            "MultiHome": true, "MultiHomeIp": "10.0.0.5", "ServerPlatform": "ALL", "EnableCluster": true, "ClutserId": "abc",
            "NoHangDetection": true, "AutoUpdate": true, "NoDinos": true, "Culture": true, "Culturelang": "fr",
            "CustomCommand": "?ServerPVE=true?AllowFlyerCarryPvE=true -NoAI", "SelectedCpuPriority": "High",
            "EnableAffinity": true, "CpuCoreStates": {"Core1CheckBox": false}, "BackupInterval": "10", "BackupFilesToKeep": 7,
            "ShutdownServer": true, "RestartAfterShutdown": true, "AdvancedShutdownTime": "04:30:00", "Sunday": true, "Monday": true,
            "PerformUpdate": true, "AdvancedRestartWarnTimes": "30,15,10,5,1"
        });
        apply_profile(&mut server, &profile);
        assert_eq!(
            (
                server.map.as_str(),
                server.custom_map,
                server.port,
                server.rcon_port,
                server.max_players
            ),
            ("Ragnarok_WP", false, 7790, 27030, 50)
        );
        assert!(!server.battleye && server.no_hang_detection && server.auto_update);
        assert_eq!((server.multihome_ip.as_str(), server.cluster_id.as_str()), ("10.0.0.5", "abc"));
        assert_eq!(server.platforms, ALL_PLATFORMS);
        assert_eq!(
            crate::launch::split_args(&server.extra_args),
            ["-NoDinos", "-culture=fr", "?ServerPVE=true", "?AllowFlyerCarryPvE=true", "-NoAI"]
        );
        assert_eq!(server.priority, 2);
        if std::thread::available_parallelism().map_or(1, |n| n.get()) > 1 {
            assert_eq!(server.cpu_mask & 1, 0, "the unticked first core is left out");
        }
        assert_eq!((server.backup_minutes, server.max_backups), (15, 7));
        assert!(server.restart_enabled && server.restart_update);
        assert_eq!((server.restart_time.as_str(), server.restart_days), ("04:30", 0b100_0001));
        assert_eq!(server.warning_times, "30,15,10,5,1");
        apply_profile(&mut server, &profile);
        assert_eq!(
            crate::launch::split_args(&server.extra_args).len(),
            5,
            "importing twice adds nothing twice"
        );
    }

    #[test]
    fn an_imported_restart_is_one_the_scheduler_plans() {
        use chrono::{Datelike, Local, Timelike};
        // A profile that had restarts in manual mode before, with nothing in its list.
        let mut server = Server {
            auto_times: false,
            manual_times: Vec::new(),
            ..Server::default()
        };
        let profile = json!({"ShutdownServer": true, "RestartAfterShutdown": true, "AdvancedShutdownTime": "04:30:00", "Sunday": true, "Monday": true});
        apply_profile(&mut server, &profile);
        let countdown = 15;
        let restart = crate::supervise::next_restart(&server, Local::now(), countdown).expect("the imported restart is planned");
        assert_eq!((restart.hour(), restart.minute()), (4, 30));
        assert!(
            matches!(restart.weekday(), chrono::Weekday::Sun | chrono::Weekday::Mon),
            "{restart}"
        );
    }

    #[test]
    fn missing_settings_take_the_originals_defaults_and_ports_come_from_the_ini() {
        let root = std::env::temp_dir().join(format!("asadm-defaults-{}", std::process::id()));
        let mut server = Server {
            folder: root.to_string_lossy().into_owned(),
            auto_update: true,
            map: "Ragnarok_WP".into(),
            ..Server::default()
        };
        std::fs::create_dir_all(root.join("Profile")).unwrap();
        std::fs::create_dir_all(server.ini_dir()).unwrap();
        std::fs::write(
            root.join("Profile").join("serverProfil.json"),
            r#"{"ServerPort":"9999","MapFile":null}"#,
        )
        .unwrap();
        std::fs::write(server.ini_dir().join("GameUserSettings.ini"), "[SessionSettings]\nPort=7801\n").unwrap();
        crate::import::adopt_install(&mut server).unwrap();
        assert_eq!(
            (server.port, server.map.as_str(), server.max_players, server.max_backups),
            (7801, "Ragnarok_WP", Server::default().max_players, 50)
        );
        assert!(!server.auto_update && server.player_backup, "left out means the original's default");
        assert_eq!(
            (server.startup_timeout_minutes, server.warning_times.as_str()),
            (10, "30,15,10,5,4,3,2,1")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn every_usable_game_port_in_the_ini_is_imported() {
        // An ASA server binds only its game port, so the top port works too.
        let root = std::env::temp_dir().join(format!("asadm-top-port-{}", std::process::id()));
        let mut server = Server {
            folder: root.to_string_lossy().into_owned(),
            ..Server::default()
        };
        std::fs::create_dir_all(root.join("Profile")).unwrap();
        std::fs::create_dir_all(server.ini_dir()).unwrap();
        std::fs::write(root.join("Profile").join("serverProfil.json"), r#"{"MapFile":null}"#).unwrap();
        for (written, expected) in [("65535", 65535), ("1024", 1024), ("1023", 1024), ("0", 1024)] {
            std::fs::write(
                server.ini_dir().join("GameUserSettings.ini"),
                format!("[SessionSettings]\nPort={written}\n"),
            )
            .unwrap();
            let result = crate::import::adopt_install(&mut server);
            assert_eq!(result.is_ok(), matches!(written, "65535" | "1024"));
            assert_eq!(server.port, expected, "Port={written}");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_omitted_no_battleye_checkbox_launches_like_explicit_false() {
        for (profile, expect_off) in [
            (json!({}), false),
            (json!({"BattlEye": null}), false),
            (json!({"BattlEye": false}), false),
            (json!({"BattlEye": true}), true),
        ] {
            let mut server = Server::default();
            apply_profile(&mut server, &with_defaults(&profile));
            assert_eq!(crate::launch::arguments(&server).contains("-NoBattlEye"), expect_off);
        }
    }

    #[test]
    fn bad_values_are_left_out() {
        let mut server = Server::default();
        let before = server.clone();
        apply_profile(
            &mut server,
            &json!({"MapFile": "../x y", "ServerPort": "80", "MaxPlayers": "999", "MultiHome": true, "MultiHomeIp": "nope",
            "ShutdownServer": true, "RestartAfterShutdown": true, "AdvancedShutdownTime": "25:00", "Monday": true, "SelectedCpuPriority": "RealTime"}),
        );
        assert_eq!(
            (
                server.map,
                server.port,
                server.max_players,
                server.multihome_ip,
                server.restart_enabled,
                server.priority
            ),
            (
                before.map,
                before.port,
                before.max_players,
                before.multihome_ip,
                false,
                before.priority
            )
        );
    }

    #[test]
    fn ticked_mods_are_imported_with_their_flags() {
        let mut server = Server::default();
        apply_mods(
            &mut server,
            &json!([
                {"ProjectId": "928988", "ModName": "Map", "IsSelected": true, "IsPassiveMod": true},
                {"ProjectId": "1000", "ModName": "Off", "IsSelected": false, "IsDevMod": true},
                {"ProjectId": "3000", "ModName": "Passive only", "IsSelected": false, "IsPassiveMod": true},
                {"ProjectId": "2000", "ModName": "Dev", "IsSelected": true, "IsDevMod": true},
                {"ProjectId": "bad", "IsSelected": true}
            ]),
        );
        assert_eq!(server.mods, [928_988, 3000, 2000], "in the file's order");
        assert_eq!(
            (server.passive_mods.as_slice(), server.dev_mods.as_slice()),
            (&[928_988, 3000][..], &[2000][..])
        );
        assert_eq!(server.mod_names[&2000], "Dev");
        let many: Vec<Value> = (1..=1500)
            .map(|id| json!({"ProjectId": id.to_string(), "IsSelected": true}))
            .collect();
        let mut crowded = Server::default();
        apply_mods(&mut crowded, &Value::Array(many));
        assert_eq!(crowded.mods.len(), MAX_MODS, "a hand-edited list can't add millions");
    }

    #[test]
    fn typed_options_cannot_replace_imported_ones() {
        let mut server = Server {
            startup_timeout_minutes: 7,
            memory_restart_gb: 30,
            ..Server::default()
        };
        let settings = with_defaults(&json!({
            "CustomCommand": "?ServerPVE=true?Port=1?RCONEnabled=False -mods=1,2 -port=1 -exclusivejoin -NoTransferFromFiltering -culture=\"de", "ZombieDetectionEnabled": false,
            "GBUsage": "35", "CutomMapActivated": true, "CutomMapPath": "D:\\Ark\\ShooterGame\\Saved\\MyMap",
        }));
        apply_switches(&mut server, &settings);
        apply_care(&mut server, &settings);
        assert_eq!(
            server.extra_args,
            "-GBUsageToForceRestart=35 ?AltSaveDirectoryName=MyMap ?ServerPVE=true -NoTransferFromFiltering"
        );
        assert_eq!(
            (server.startup_timeout_minutes, server.memory_restart_gb),
            (0, 30),
            "the watch is off, and memory is left to the game's switch"
        );
    }

    #[test]
    fn the_server_list_is_read_from_profils() {
        let home = std::env::temp_dir().join(format!("asadm-test-{}", std::process::id()));
        let install = home.join("Island");
        std::fs::create_dir_all(install.join("Profile")).unwrap();
        let list = json!([{"Name": "Island", "ServerPath": install.to_string_lossy(), "IsSelected": true}, {"Name": "Gone", "ServerPath": "Z:\\nowhere"}, {"Name": "Twice", "ServerPath": install.to_string_lossy()}]);
        std::fs::write(home.join("profils.json"), list.to_string()).unwrap();
        std::fs::write(home.join("config.json"), r#"{"Port":6001,"ListenExternally":true}"#).unwrap();
        std::fs::write(
            install.join("Profile").join("serverProfil.json"),
            r#"{"DiscordBotToken":"tok","discordChannelId":"123"}"#,
        )
        .unwrap();
        let mut skipped = Vec::new();
        let (found, left_out, _) = listed(json(&home.join("profils.json")).as_ref(), &mut skipped);
        assert_eq!(skipped.len(), 2);
        assert!(skipped[0].contains("Gone") && skipped[1].contains("Twice"));
        assert_eq!(
            (found, left_out),
            (vec![("Island".to_string(), install.clone())], 1),
            "a folder that is gone is counted, a repeat isn't"
        );
        assert!(problem(&home).is_none());
        std::fs::write(home.join("profils.json"), "{}").unwrap();
        assert!(problem(&home).is_some(), "a profils.json that isn't a list is damaged");
        std::fs::write(home.join("profils.json"), "[]").unwrap();
        assert!(problem(&home).is_none() && listed(json(&home.join("profils.json")).as_ref(), &mut skipped).0.is_empty());
        std::fs::write(home.join("profils.json"), list.to_string()).unwrap();
        let mut config = Config::default();
        let port = config.web_port;
        let p = json(&install.join("Profile/serverProfil.json"));
        apply_app(&mut config, json(&home.join("config.json")).as_ref(), p.iter());
        assert_eq!(
            (config.web_port, config.web_lan),
            (port, false),
            "a port browsers refuse is left out, and the page stays local"
        );
        assert_eq!((config.discord_token.as_str(), config.status_channel.as_str()), ("tok", "123"));
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn imported_web_port_does_not_collide_with_dynamic_or_server_ports() {
        let mut config = Config {
            dynamic_port: 8765,
            web_port: 8766,
            ..Config::default()
        };
        config.servers.push(Server {
            rcon_enabled: true,
            rcon_port: 27020,
            ..Server::default()
        });
        apply_app(&mut config, Some(&json!({"Port": 8765})), std::iter::empty());
        assert_eq!(config.web_port, 8766, "must not collide with dynamic_port");
        apply_app(&mut config, Some(&json!({"Port": 27020})), std::iter::empty());
        assert_eq!(config.web_port, 8766, "must not collide with a server RCON port");
        apply_app(&mut config, Some(&json!({"Port": 8780})), std::iter::empty());
        assert_eq!(config.web_port, 8780);
    }
}
