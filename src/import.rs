//! What can be read from a server already on this PC, whichever manager ran it.
use crate::arkasm_db::{flag, get, number};
use crate::config::{Message, Server};
use crate::ini;
use crate::schedule::ALL_DAYS;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
mod review;
mod source;
pub(crate) use review::{plain_map, set_map, worlds, Install, InstallFacts, World};
pub(crate) use source::{optional_bytes, read_install, read_install_checked, read_json, summary, Fingerprint, Settings, Source};

/// A Windows path needs an explicit mapping before a Linux import can use it.
pub(crate) fn foreign_path(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    let drive = bytes.get(1) == Some(&b':') && bytes[0].is_ascii_alphabetic();
    cfg!(target_os = "linux") && (drive || bytes.contains(&b'\\') || bytes.starts_with(b"//"))
}

pub(crate) fn check_host_path(path: &Path) -> Result<(), String> {
    if foreign_path(path) {
        return Err(format!("Map {} to a path on this host before importing it.", path.display()));
    }
    if !path.is_absolute() || crate::paths::host::refused(path) {
        return Err(format!("Choose an absolute path on this host for {}.", path.display()));
    }
    Ok(())
}

pub const MAPS: [&str; 12] = [
    "TheIsland_WP",
    "ScorchedEarth_WP",
    "TheCenter_WP",
    "Aberration_WP",
    "Extinction_WP",
    "Ragnarok_WP",
    "Astraeos_WP",
    "Valguero_WP",
    "LostColony_WP",
    "Genesis_WP",
    "Dragontopia_WP",
    "BobsMissions_WP",
];

/// `TheIsland_WP` -> `The Island`.
pub fn map_name(map: &str) -> String {
    let plain = map.trim_end_matches("_WP");
    let mut out = String::new();
    for c in plain.chars() {
        if c.is_uppercase() && !out.is_empty() {
            out.push(' ');
        }
        out.push(c);
    }
    out
}

/// A map's name as people know it, or exactly as it was written for one this app doesn't know, such as a mod's.
pub(crate) fn shown_map(map: &str) -> String {
    if MAPS.iter().any(|known| known.eq_ignore_ascii_case(map)) {
        map_name(map)
    } else {
        map.to_owned()
    }
}

/// Finds the server root from any folder inside or above an install.
pub fn find_root(start: &Path) -> Option<PathBuf> {
    find_roots(start).ok()?.into_iter().next()
}

/// The install a folder is in, or every one directly in it, by name. At least one, or why there is none: a folder
/// that is gone and one that can't be read need different things done about them.
pub(crate) fn find_roots(start: &Path) -> Result<Vec<PathBuf>, String> {
    const GONE: &str = "That folder can't be found. Check that its drive is connected.";
    const LOCKED: &str = if cfg!(windows) {
        "Windows didn't let the Hub read that folder. Check its permissions, or open the Hub as administrator."
    } else {
        "The Hub isn't allowed to read that folder. Check its permissions."
    };
    let exe = Path::new("ShooterGame")
        .join("Binaries")
        .join("Win64")
        .join("ArkAscendedServer.exe");
    if let Some(root) = start.ancestors().find(|folder| folder.join(&exe).is_file()) {
        return Ok(vec![root.to_path_buf()]);
    }
    let locked = std::cell::Cell::new(false);
    let holds = |folder: &Path| match std::fs::metadata(folder.join(&exe)) {
        Ok(found) => found.is_file(),
        Err(error) => {
            locked.set(locked.get() || error.kind() == ErrorKind::PermissionDenied);
            false
        }
    };
    let listed = std::fs::read_dir(start).and_then(|entries| {
        entries
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<Vec<_>>>()
    });
    let mut roots = match listed {
        Ok(folders) => folders,
        Err(error) if error.kind() == ErrorKind::PermissionDenied => return Err(LOCKED.into()),
        // A file, or something else that is there and holds no server.
        Err(_) if start.is_file() => Vec::new(),
        Err(_) => return Err(GONE.into()),
    };
    roots.retain(|folder| holds(folder));
    roots.sort();
    if !roots.is_empty() {
        Ok(roots)
    } else if locked.get() {
        Err("No ARK server was found there, but a folder in it couldn't be read. Pick the folder that holds ShooterGame.".into())
    } else {
        Err("No ARK server was found in that folder. Pick the folder that holds ShooterGame.".into())
    }
}

/// Whether a server made in `folder` would start on the files of an ARK server already there, over its name and
/// passwords, or land among its files. One installed straight onto a drive is only its own folders, not the drive.
pub fn holds_a_server(folder: &Path) -> bool {
    let exe = Path::new("ShooterGame")
        .join("Binaries")
        .join("Win64")
        .join("ArkAscendedServer.exe");
    folder
        .ancestors()
        .any(|install| install.join(&exe).is_file() && among(install, folder))
}

/// Whether `folder`, in or at an install, is part of it.
pub(crate) fn among(install: &Path, folder: &Path) -> bool {
    install.parent().is_some()
        || install == folder
        || ["ShooterGame", "Engine", "steamapps"]
            .iter()
            .any(|own| folder.starts_with(install.join(own)))
}

const MAX_IMPORTED_BACKUPS: u64 = 1000;
const MAX_SETTINGS_FILE: u64 = 16 * 1024 * 1024;
const MAX_IMPORTED_MESSAGES: usize = 200;
/// More mods than any server runs; a hand-edited file could list millions.
const MAX_IMPORTED_MODS: usize = 1000;
/// What the other manager calls each platform, then the launch code for it.
const PLATFORM_KEYS: [(&str, &str); 4] = [
    ("PlatformPC", "PC"),
    ("PlatformPS5", "PS5"),
    ("PlatformXbox", "XSX"),
    ("PlatformWinStore", "WINGDK"),
];
/// Windows priority classes, then the position in `process::PRIORITY_NAMES`. Realtime is left out, as it can freeze the PC.
const IMPORTED_PRIORITIES: [(u64, u8); 5] = [(32, 0), (32768, 1), (128, 2), (16384, 4), (64, 5)];

/// Whole seconds in a .NET time span such as "02:00:00" or "1.00:00:00".
fn span_seconds(text: &str) -> Option<u64> {
    let mut parts = text.trim().split(':');
    let (first, minutes, seconds) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let (days, hours) = first.split_once('.').unwrap_or(("0", first));
    let (days, hours, minutes, seconds): (u64, u64, u64, u64) = (
        days.parse().ok()?,
        hours.parse().ok()?,
        minutes.parse().ok()?,
        seconds.split('.').next()?.parse().ok()?,
    );
    if hours >= 24 || minutes >= 60 || seconds >= 60 || days >= 400 {
        return None;
    }
    Some(((days * 24 + hours) * 60 + minutes) * 60 + seconds)
}

/// The "HH:MM" of a time of day, which is how this app keeps one.
fn clock_text(seconds: u64) -> Option<String> {
    (seconds < 86400).then(|| format!("{:02}:{:02}", seconds / 3600, seconds / 60 % 60))
}

/// Converts one scheduled message as the other manager keeps it. Its day bits already run Monday
/// to Sunday as ours do.
pub fn imported_message(value: &serde_json::Value) -> Option<Message> {
    // A line break would split the text the server is sent into separate commands.
    let flat = |text: &str| {
        text.chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect::<String>()
            .trim()
            .to_string()
    };
    let text = get(value, "message").as_str().map(flat).filter(|text| !text.is_empty())?;
    let fixed_time = flag(get(value, "useFixedTime")).unwrap_or(false);
    // The other manager resets an interval under a minute or a time past 23:59:59 to an hour.
    let seconds = span_seconds(get(value, "interval").as_str()?)?;
    let seconds = if (fixed_time || seconds >= 60) && seconds <= 86399 {
        seconds
    } else {
        3600
    };
    let mut message = Message {
        text,
        fixed_time,
        ..Message::default()
    };
    if fixed_time {
        message.time = clock_text(seconds)?;
    } else {
        message.minutes = u32::try_from(seconds / 60).ok()?.clamp(1, 1439);
    }
    if let Some(days) = crate::arkasm_db::uint(get(value, "daysMask")) {
        message.days = (days & u64::from(ALL_DAYS)) as u8;
    }
    message.name = flat(get(value, "name").as_str().unwrap_or_default());
    message.send_immediately = flag(get(value, "sendImmediately")).unwrap_or(false);
    message.paused = flag(get(value, "paused")).unwrap_or(false);
    // The other manager puts "ServerChat " (on unless saved off)
    // or the broadcast command before the text, and sends the text by itself, as a command, when neither is on.
    let (chat, broadcast) = (
        flag(get(value, "serverChat")).unwrap_or(true),
        flag(get(value, "broadcast")).unwrap_or(false),
    );
    message.rcon = flag(get(value, "rcon")).unwrap_or(false) || !(chat || broadcast);
    message.broadcast = !message.rcon && broadcast;
    Some(message)
}

/// Takes what it can from the settings file ArkASM keeps one folder above a server. Whatever the
/// file doesn't hold, or holds in a form this app can't use, stays as it is.
fn apply_manager_settings(server: &mut Server, settings: &serde_json::Value) {
    if let Some(port) = number::<u16>(get(settings, "ServerPort"), 1024..=u64::from(u16::MAX)) {
        server.port = port;
    }
    // The console is TCP and the game UDP, so it may share the game port's number.
    if let Some(port) = number::<u16>(get(settings, "RconPort"), 1024..=u64::from(u16::MAX)) {
        server.rcon_port = port;
    }
    // It goes onto the command line, so no spaces, quotes or control characters.
    if let Some(cluster) = get(settings, "ClusterID")
        .as_str()
        .map(str::trim)
        .filter(|c| !c.is_empty() && c.len() <= 64 && !c.chars().any(|c| c.is_control() || c.is_whitespace() || c == '"'))
    {
        cluster.clone_into(&mut server.cluster_id);
    }
    // The map goes into the command line, so only plain map names are taken.
    if let Some(map) = get(settings, "ServerMap")
        .as_str()
        .map(str::trim)
        .filter(|map| !map.is_empty() && map.len() <= 64 && map.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
    {
        map.clone_into(&mut server.map);
        server.custom_map = flag(get(settings, "UseCustomMap")).unwrap_or(false) || !MAPS.contains(&map);
        server.map_mod = crate::arkasm_db::uint(get(settings, "MapModId")).filter(|id| *id != 0 && server.custom_map);
    }
    if let Some(password) = get(settings, "RconPassword")
        .as_str()
        .filter(|p| !p.is_empty() && !p.chars().any(|c| c.is_control() || c.is_whitespace()))
    {
        password.clone_into(&mut server.rcon_password);
    }
    if let Some(players) = number(get(settings, "MaxPlayers"), 1..=255) {
        server.max_players = players;
    }
    if flag(get(settings, "UseMultiHome")) == Some(true) {
        if let Some(ip) = get(settings, "MultiHomeIP")
            .as_str()
            .map(str::trim)
            .filter(|ip| ip.parse::<std::net::IpAddr>().is_ok())
        {
            ip.clone_into(&mut server.multihome_ip);
        }
    }
    if let Some(on) = flag(get(settings, "NoBattleEye")) {
        server.battleye = !on;
    }
    let platforms: Vec<String> = PLATFORM_KEYS
        .iter()
        .filter(|(key, _)| flag(get(settings, key)) == Some(true))
        .map(|(_, code)| (*code).to_string())
        .collect();
    // At least one has to stay on, or nobody could join.
    if !platforms.is_empty() {
        server.platforms = platforms;
    }
    for (key, field) in [
        ("AutoStart", &mut server.auto_start),
        ("AutoUpdate", &mut server.auto_update),
        ("ConsoleTimeStamps", &mut server.console_timestamps),
        ("RconEnabled", &mut server.rcon_enabled),
        ("ForceRespawnDinos", &mut server.force_respawn_dinos),
        ("NoWildBabies", &mut server.no_wild_babies),
        ("NoGameAnalytics", &mut server.no_game_analytics),
        ("ExclusiveJoin", &mut server.exclusive_join),
        ("AutoManagedMods", &mut server.auto_managed_mods),
        ("StartAllIgnored", &mut server.skip_multi),
        ("AutomaticallyCreateFirewallRule", &mut server.firewall_rule),
        ("UseArkServerAPI", &mut server.use_server_api),
        ("AutoUpdateAsaApi", &mut server.auto_update_api),
        ("DailyRestartScheduleEnabled", &mut server.restart_enabled),
        ("AutoCalculateRestartTimes", &mut server.auto_times),
        ("DailyRestartForceUpdate", &mut server.restart_update),
        ("ResetModsOnScheduledRestart", &mut server.reset_mods_on_restart),
        ("EnableAdvancedBackupManagement", &mut server.advanced_backups),
        ("EnableAdvancedBackupRetention", &mut server.tiered_backups),
        ("IncludeProfiles", &mut server.include_profiles),
        ("IncludeClustersFolder", &mut server.include_cluster),
        ("PauseScheduledMessages", &mut server.pause_messages),
    ] {
        if let Some(on) = flag(get(settings, key)) {
            *field = on;
        }
    }
    // The folder goes straight to the command line, so it has to be a plain absolute path.
    if let Some(folder) = get(settings, "ClusterDirOverride")
        .as_str()
        .map(str::trim)
        .filter(|f| check_host_path(Path::new(f)).is_ok() && !f.chars().any(|c| c.is_control() || c == '"'))
    {
        folder.clone_into(&mut server.cluster_dir);
    }
    // Zero would delete every automatic backup, so only what the settings page allows is taken.
    if let Some(count) = number(get(settings, "MaxBackups"), 1..=MAX_IMPORTED_BACKUPS) {
        server.max_backups = count;
    }
    // After the switches above, as how long a backup may wait depends on one of them.
    if let Some(minutes) = number(
        get(settings, "BackupsPeriodMinutes"),
        15..=u64::from(server.longest_backup_period()),
    ) {
        server.backup_minutes = minutes;
    }
    if let Some(hours) = number(get(settings, "KeepAllBackupsHours"), 0..=720) {
        server.keep_all_hours = hours;
    }
    if let Some(days) = number(get(settings, "KeepBackupsPerDayDays"), 0..=365) {
        server.per_day_days = days;
    }
    if let Some(count) = number(get(settings, "BackupsPerDayToKeep"), 1..=96) {
        server.per_day = count;
    }
    if let Some(days) = number(get(settings, "KeepDailyBackupsDays"), 0..=3650) {
        server.daily_days = days;
    }
    // Alerts are sent to this, so it has to be a secure web address. Newer ArkASM files use links looked up by name and never this one, so it is skipped for them.
    if !WEBHOOK_MESSAGES.iter().any(|key| get(settings, key).is_object()) {
        if let Some(link) = crate::arkasm_db::secure_link(get(settings, "WebhookURL")) {
            server.webhook_url = link;
        }
    }
    apply_webhooks(server, settings);
    apply_restart_settings(server, settings);
    apply_wipe_settings(server, settings);
    // The list holds CPUs by number. This app keeps the first 64 in a mask and the rest in a list.
    if let Some(cpus) = get(settings, "CpuAffinity").as_array().filter(|cpus| !cpus.is_empty()) {
        let mut numbers: Vec<u32> = cpus.iter().filter_map(|cpu| number(cpu, 0..=1023)).collect();
        numbers.sort_unstable();
        numbers.dedup();
        server.cpu_mask = numbers.iter().filter(|cpu| **cpu < 64).fold(0, |mask, cpu| mask | 1 << cpu);
        server.cpu_extra = numbers.into_iter().filter(|cpu| *cpu >= 64).collect();
    }
    if let Some((_, level)) =
        crate::arkasm_db::uint(get(settings, "CpuPriority")).and_then(|class| IMPORTED_PRIORITIES.iter().find(|(known, _)| *known == class))
    {
        server.priority = *level;
    }
    if flag(get(settings, "EventColorsChanceOverrideEnabled")) == Some(true) {
        if let Some(chance) = get(settings, "EventColorsChanceOverride")
            .as_f64()
            .filter(|chance| (0.0..=1.0).contains(chance))
        {
            server.event_colour_chance = Some(chance as f32);
        }
    }
    for (key, command) in [
        ("ShuttingDownRconCommand", &mut server.shutdown_command),
        ("CountDownStartedRconCommand", &mut server.countdown_command),
    ] {
        if flag(get(settings, &format!("{key}Enabled"))) == Some(true) {
            if let Some(text) = get(settings, key)
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty() && !text.chars().any(char::is_control))
            {
                text.clone_into(command);
            }
        }
    }
    let messages: Vec<Message> = get(settings, "ScheduledMessages")
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .take(MAX_IMPORTED_MESSAGES)
        .filter_map(imported_message)
        .collect();
    if !messages.is_empty() {
        server.messages = messages;
    }
    if let Some(entries) = get(settings, "ServerMods").as_array() {
        crate::mods::import_list(server, &[], true);
        for entry in entries.iter().take(MAX_IMPORTED_MODS) {
            let id = crate::arkasm_db::uint(get(entry, "Id"));
            let name = get(entry, "Name").as_str().unwrap_or_default();
            add_imported_mod(server, id, name, flag(get(entry, "devMode")) == Some(true));
        }
    }
    // Its own command line box holds options and switches typed after the generated ones.
    if let Some(typed) = get(settings, "UserCommandLine").as_str().filter(|t| !t.trim().is_empty()) {
        crate::asadm::apply_switches(server, &serde_json::json!({ "CustomCommand": typed }));
    }
}

/// The alert messages ArkASM keeps for each server, in the order of `webhooks::ALERTS`.
const WEBHOOK_MESSAGES: [&str; 8] = [
    "WebhookStartMsg",
    "WebhookRunningMsg",
    "WebhookStoppingMsg",
    "WebhookStoppedMsg",
    "WebhookUpdatingMsg",
    "WebhookPlayerMsg",
    "WebhookGlobalChatMsg",
    "WebhookAdminCmdMsg",
];

/// Each alert's switch, wording and saved link. Nothing is sent unless the server's own webhook switch is on
/// and a countdown goes out as a chat message to the chat link.
fn apply_webhooks(server: &mut Server, settings: &serde_json::Value) {
    if !WEBHOOK_MESSAGES.iter().any(|key| get(settings, key).is_object()) {
        return;
    }
    let all_on = flag(get(settings, "WebhooksEnabled")).unwrap_or(false);
    let plain = |value: &serde_json::Value| {
        value
            .as_str()
            .map(str::trim)
            .filter(|t| !t.chars().any(char::is_control))
            .map(str::to_string)
    };
    for (rule, key) in server.alerts.iter_mut().zip(WEBHOOK_MESSAGES) {
        let entry = get(settings, key);
        if entry.is_object() {
            rule.enabled = all_on && flag(get(entry, "Enabled")).unwrap_or(false);
            rule.message = plain(get(entry, "Message")).unwrap_or_default();
            rule.hook = plain(get(entry, "WebHookName")).unwrap_or_default();
        }
    }
    let chat = get(settings, "WebhookGlobalChatMsg");
    if let Some(rule) = server.alerts.get_mut(crate::webhooks::COUNTDOWN) {
        rule.enabled =
            all_on && flag(get(chat, "Enabled")).unwrap_or(false) && flag(get(settings, "WebHooksSendCountdownMessages")).unwrap_or(true);
        rule.hook = plain(get(chat, "WebHookName")).unwrap_or_default();
    }
    if let Some(on) = flag(get(settings, "WebHooksInclude10SecondCountdown")) {
        server.alert_ten_seconds = on;
    }
    if let Some(on) = flag(get(settings, "WebhooksUseServerFolderName")) {
        server.alert_folder_name = on;
    }
}

fn apply_restart_settings(server: &mut Server, settings: &serde_json::Value) {
    if let (Some(hour), Some(minute)) = (
        number::<u32>(get(settings, "DailyRestartHour"), 0..=23),
        number::<u32>(get(settings, "DailyRestartMinute"), 0..=59),
    ) {
        server.restart_time = format!("{hour:02}:{minute:02}");
    }
    if let Some(count) = number(get(settings, "DailyRestartCount"), 1..=24) {
        server.restarts_per_day = count;
    }
    if let Some(list) = get(settings, "ManualRestartTimes").as_array() {
        let mut times: Vec<String> = list
            .iter()
            .filter_map(|entry| clock_text(span_seconds(get(entry, "time").as_str()?)?))
            .collect();
        times.sort();
        times.dedup();
        server.manual_times = times;
    }
    // The other manager lists its days from Sunday, and this app's day bits start at Monday.
    if let Some(days) = get(settings, "ScheduledDays").as_array().filter(|days| days.len() == 7) {
        server.restart_days = days
            .iter()
            .enumerate()
            .filter(|(_, on)| flag(on) == Some(true))
            .fold(0, |mask, (i, _)| mask | crate::schedule::wipe_day_bit(i as u8));
    }
}

fn apply_wipe_settings(server: &mut Server, settings: &serde_json::Value) {
    // Both count their days from Sunday = 0.
    if let Some(day) = number(get(settings, "ServerWipesDay"), 0..=6) {
        server.wipe_day = day;
    }
    // Its periods are numbered 1 for weeks and 2 for months.
    if let Some(period) = crate::arkasm_db::uint(get(settings, "ServerWipesPeriod")).filter(|period| (1..=2).contains(period)) {
        server.wipe_weeks = period == 1;
    }
    if let Some(count) = number(
        get(settings, "ServerWipesFrequency"),
        1..=u64::from(crate::schedule::WIPE_FREQUENCY_MOST),
    ) {
        server.wipe_frequency = count;
    }
    // A date and time, of which only the day is kept.
    let date = get(settings, "NextWipeDate")
        .as_str()
        .and_then(|text| text.get(..10))
        .and_then(|day| chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d").ok());
    if let Some(date) = date {
        server.next_wipe = Some(date.format("%Y-%m-%d").to_string());
        server.skip_due_wipe(chrono::Local::now().date_naive());
    }
}

fn add_imported_mod(server: &mut Server, id: Option<u64>, name: &str, dev: bool) {
    let Some(id) = id.filter(|id| *id != 0) else { return };
    server.add_mod(id);
    if dev && !server.dev_mods.contains(&id) {
        server.dev_mods.push(id);
    }
    if !name.is_empty() {
        server.mod_names.insert(id, name.to_string());
    }
}

#[cfg(test)]
fn manager_settings_problem(folder: &Path) -> Option<String> {
    Settings::read(folder, Source::Auto).err()
}
#[cfg(test)]
fn import_manager_settings(server: &mut Server, folder: &Path) -> bool {
    Settings::read(folder, Source::Auto).unwrap().apply(server, folder).unwrap()
}

/// Reads what it can from an existing install, so importing needs no retyping. A missing file has nothing
/// to read, but a file that couldn't be read is an error, as its passwords would be taken as blank.
pub fn import_settings(server: &mut Server) -> std::io::Result<()> {
    let path = server.ini_dir().join("GameUserSettings.ini");
    let Some(bytes) = optional_bytes(&path, MAX_INI)? else {
        return Ok(());
    };
    let text = settings_text(&bytes)?;
    apply_ini_settings(server, &text)
}

/// The text of a settings file. One of another encoding that doesn't say so, or one a crash left full of zeros, holds
/// no section that can be read, and its passwords would be taken as blank.
pub(crate) fn settings_text(bytes: &[u8]) -> std::io::Result<String> {
    let text = ini::decode_ansi(bytes)?;
    let section = |line: &str| line.trim().starts_with('[') && line.trim().ends_with(']');
    if text.contains('\0') && !text.lines().any(section) {
        return Err(std::io::Error::new(ErrorKind::InvalidData, NOT_TEXT));
    }
    Ok(text)
}

const NOT_TEXT: &str =
    "This file is damaged or saved in a way that can't be read, so nothing was taken from it. Open it in Notepad, save it as UTF-8 and try again.";
pub(crate) const MAX_INI: u64 = 64 * 1024 * 1024;
pub(crate) fn apply_ini_settings(server: &mut Server, text: &str) -> std::io::Result<()> {
    if let Some(value) = ini::get(text, "ServerSettings", "RCONEnabled") {
        server.rcon_enabled = match value.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "Check RCONEnabled in GameUserSettings.ini. Use True or False.",
                ))
            }
        };
    }
    if let Some(port) = ini::get(text, "SessionSettings", "Port") {
        server.port = port.trim().parse::<u16>().ok().filter(|p| *p >= 1024).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Check the game port in GameUserSettings.ini. Use 1024 to 65535.",
            )
        })?;
    }
    if let Some(name) = ini::get(text, "SessionSettings", "SessionName") {
        server.session_name = name;
    }
    // Starting the server writes these back, so an imported message has to be kept.
    if let Some(message) = ini::get(text, "MessageOfTheDay", "Message") {
        server.motd = message.replace("\\n", "\n");
    }
    if let Some(seconds) = ini::get(text, "MessageOfTheDay", "Duration").and_then(|d| d.parse().ok()) {
        server.motd_seconds = seconds;
    }
    if let Some(password) = ini::get(text, "ServerSettings", "ServerAdminPassword").filter(|p| !p.is_empty()) {
        server.rcon_password = password;
    }
    // A join password typed in the wizard wins, so importing can't quietly open the server.
    if let Some(password) =
        ini::get(text, "ServerSettings", "ServerPassword").filter(|p| !p.is_empty() && server.server_password.is_empty())
    {
        server.server_password = password;
    }
    if let Some(players) = ini::get(text, "/Script/Engine.GameSession", "MaxPlayers")
        .and_then(|p| p.trim().parse().ok())
        .filter(|p| (1..=255).contains(p))
    {
        server.max_players = players;
    }
    if let Some(port) = ini::get(text, "ServerSettings", "RCONPort")
        .and_then(|p| p.trim().parse::<u16>().ok())
        .filter(|p| *p >= 1024)
    {
        server.rcon_port = port;
    }
    Ok(())
}

#[cfg(test)]
pub fn adopt_install(server: &mut Server) -> Result<(), String> {
    let settings = Settings::read(Path::new(&server.folder), Source::Auto)?;
    read_install(server, &settings).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_arkasm_intervals_are_rejected_before_conversion() {
        for value in [
            "18446744073709551615.00:00:00",
            "18446744073709551615:00:00",
            "00:18446744073709551615:00",
        ] {
            assert_eq!(span_seconds(value), None);
        }
        assert_eq!(span_seconds("01.00:00:01"), Some(86401));
    }

    #[test]
    fn arkasm_preserves_explicit_dev_mod_selections_in_preview_and_launch() {
        let mut server = Server::default();
        let settings = serde_json::json!({"ServerMods":[
            {"Id":"123","devMode":true}, {"Id":234,"devMode":false}, {"Id":345,"DevMode":"True"}
        ]});
        apply_manager_settings(&mut server, &settings);
        assert_eq!(server.dev_mods, [123, 345]);
        assert!(summary(&server, false).contains("123-dev, 234, 345-dev"));
        assert!(crate::launch::arguments(&server).contains("-mods=123-dev,234,345-dev"));
    }

    #[test]
    fn existing_install_preserves_legacy_text_ports_and_disabled_rcon() {
        let root = crate::paths::TestDir::new("ini-policy");
        let mut server = Server {
            folder: root.join("install").display().to_string(),
            ..Default::default()
        };
        std::fs::create_dir_all(server.ini_dir()).unwrap();
        let file = server.ini_dir().join("GameUserSettings.ini");
        std::fs::write(&file,b"[SessionSettings]\nSessionName=Caf\xe9\nPort=7817\n[ServerSettings]\nRCONEnabled=False\nRCONPort=27112\nServerPassword=Caf\xe9\n").unwrap();
        adopt_install(&mut server).unwrap();
        assert_eq!((server.port, server.rcon_port, server.rcon_enabled), (7817, 27112, false));
        assert_eq!(server.session_name, "Café");
        assert_eq!(server.server_password, "Café");
        assert!(!summary(&server, true).contains("Café"));
        assert!(crate::launch::arguments(&server).contains("?RCONEnabled=False"));
        std::fs::write(file, "[ServerSettings]\nRCONEnabled=Maybe\n").unwrap();
        assert!(adopt_install(&mut server).is_err());
    }

    #[test]
    fn verify_both_copied_inis_before_publishing_the_import() {
        let root = crate::paths::TestDir::new("verify-copy");
        let mut source = Server {
            folder: root.join("source").display().to_string(),
            ..Default::default()
        };
        let target = Server {
            folder: root.join("target").display().to_string(),
            ..Default::default()
        };
        for server in [&source, &target] {
            std::fs::create_dir_all(server.ini_dir()).unwrap();
            std::fs::write(server.ini_dir().join("GameUserSettings.ini"), "[ServerSettings]\nRCONEnabled=False").unwrap();
            std::fs::write(server.ini_dir().join("Game.ini"), "[Test]\nA=1").unwrap();
        }
        let settings = Settings::default();
        let expected = read_install(&mut source, &settings).unwrap();
        let user = "GameUserSettings.ini";
        std::fs::remove_file(target.ini_dir().join(user)).unwrap();
        let checked = read_install_checked(&mut source, &settings, Some(&target)).unwrap();
        assert_eq!(checked.fingerprint, expected);
        assert_eq!(checked.user_settings.unwrap(), std::fs::read(source.ini_dir().join(user)).unwrap());
        std::fs::write(source.ini_dir().join(user), "[Test]\nA=2").unwrap();
        assert_ne!(
            read_install_checked(&mut source, &settings, Some(&target)).unwrap().fingerprint,
            expected
        );
        std::fs::write(target.ini_dir().join("Game.ini"), "[Test]\nA=2").unwrap();
        assert!(read_install_checked(&mut source, &settings, Some(&target)).is_err());
    }

    #[test]
    fn mixed_sources_are_explicit_and_command_mods_do_not_override_a_selection() {
        let root = crate::paths::TestDir::new("manager-selection");
        let install = root.join("install");
        let ark = root.join("Settings.config");
        let asa = install.join("Profile/serverProfil.json");
        std::fs::create_dir_all(asa.parent().unwrap()).unwrap();
        std::fs::write(
            &ark,
            r#"{"ServerMap":"Aberration_WP","UserCommandLine":"-mods=\"123,123,456-dev\" -passivemods=333 -activeevent=TurkeyTrial"}"#,
        )
        .unwrap();
        std::fs::write(&asa, r#"{"MapFile":"Ragnarok_WP.ark","CustomCommand":"-mods=987"}"#).unwrap();
        assert!(Settings::read(&install, Source::Auto).is_err());
        let read = |source| {
            let mut s = Server::default();
            Settings::read(&install, source)?.apply(&mut s, &install)?;
            Ok::<_, String>(s)
        };
        let s = read(Source::Ark).unwrap();
        assert_eq!(s.map, "Aberration_WP");
        assert_eq!(s.mods, [123, 456, 333]);
        assert_eq!(s.passive_mods, [333]);
        assert_eq!(s.dev_mods, [456]);
        let line = crate::launch::arguments(&s).to_ascii_lowercase();
        assert_eq!(line.matches("-mods=").count(), 1);
        assert_eq!(line.matches("-activeevent=turkeytrial").count(), 1);
        assert_eq!(read(Source::Asa).unwrap().mods, [987]);
        std::fs::write(&ark, r#"{"UserCommandLine":"-mods=invalid"}"#).unwrap();
        assert!(read(Source::Ark).is_err());
        std::fs::write(&ark, r#"{"UserCommandLine":"\"-mods=123\""}"#).unwrap();
        assert_eq!(read(Source::Ark).unwrap().mods, [123]);
        std::fs::write(&ark, r#"{"UserCommandLine":"-mods=\"123"}"#).unwrap();
        assert!(read(Source::Ark).is_err());
        std::fs::write(&asa, r#"{"MapFile":"../invalid"}"#).unwrap();
        assert!(read(Source::Asa).is_err());
        std::fs::write(
            &asa,
            r#"{"EnableCluster":true,"EnableClusterCustomPath":true,"ClutserPath":"relative"}"#,
        )
        .unwrap();
        assert!(read(Source::Asa).is_err());
        std::fs::write(&ark, r#"{"ServerMods":[],"UserCommandLine":"-mods=123"}"#).unwrap();
        assert!(read(Source::Ark).unwrap().mods.is_empty());
        std::fs::write(&ark, "{").unwrap();
        assert!(read(Source::Ark).is_err());
        std::fs::write(root.join("Settings.config.lastgood"), r#"{"ServerMap":"Aberration_WP"}"#).unwrap();
        assert!(Settings::read(&install, Source::Ark).unwrap().recovered);
        std::fs::write(asa, "[").unwrap();
        assert!(read(Source::Asa).is_err());
    }

    #[test]
    fn an_explicit_empty_or_unselected_manager_list_does_not_load_downloaded_mods() {
        let root = std::env::temp_dir().join(format!("hub-manager-empty-mods-{}", crate::config::new_id()));
        let folder = root.join("Ark");
        let profile = folder.join("Profile").join("modInfos.json");
        std::fs::create_dir_all(profile.parent().unwrap()).unwrap();
        let server = Server {
            folder: folder.to_string_lossy().into_owned(),
            ..Server::default()
        };
        let library = crate::mods::library_path(&server);
        std::fs::create_dir_all(library.parent().unwrap()).unwrap();
        std::fs::write(&library, r#"{"installedMods":[{"details":{"iD":42,"name":"On disk"}}]}"#).unwrap();
        let imported = |mut server: Server| {
            import_manager_settings(&mut server, &folder);
            server
        };
        assert!(
            imported(server.clone()).mods.is_empty(),
            "downloaded mods are not selected automatically"
        );
        for contents in ["[]", r#"[{"ProjectId":"42","IsSelected":false,"IsPassiveMod":false}]"#] {
            std::fs::write(&profile, contents).unwrap();
            let result = imported(server.clone());
            assert!(result.mods.is_empty());
            assert!(!crate::launch::arguments(&result).contains("-mods="));
        }
        std::fs::remove_file(&profile).unwrap();
        std::fs::write(root.join("Settings.config"), r#"{"ServerMods":[]}"#).unwrap();
        assert!(imported(server).mods.is_empty(), "ArkASM's empty list also suppresses fallback");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_damaged_settings_file_is_reported_but_a_missing_one_is_not() {
        let root = std::env::temp_dir().join(format!("hub-settings-problem-{}", std::process::id()));
        let folder = root.join("Island");
        std::fs::create_dir_all(&folder).unwrap();
        assert_eq!(manager_settings_problem(&folder), None);
        std::fs::write(root.join("Settings.config"), "not json").unwrap();
        assert!(manager_settings_problem(&folder).is_some_and(|problem| problem.contains("damaged")));
        std::fs::write(root.join("Settings.config"), "{}").unwrap();
        assert_eq!(manager_settings_problem(&folder), None);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn another_managers_settings_come_across_and_a_console_port_that_cant_work_is_ignored() {
        let mut server = Server {
            map: "TheIsland_WP".into(),
            rcon_port: 27020,
            ..Server::default()
        };
        let settings = serde_json::json!({
            "ServerPort": 7790, "ClusterID": "main", "AutoStart": true, "AutoUpdate": true, "ConsoleTimeStamps": false, "MaxBackups": 12,
            "WebhookURL": "https://example.org/hook", "ServerMap": "Ragnarok_WP", "RconPort": 1,
            "ServerMods": [{ "Id": "123", "Name": "Structures" }, { "Id": 456 }, { "Name": "No ID" }],
        });
        apply_manager_settings(&mut server, &settings);
        assert_eq!(
            (server.port, server.cluster_id.as_str(), server.auto_start, server.auto_update),
            (7790, "main", true, true)
        );
        assert!(!server.console_timestamps);
        assert_eq!(server.webhook_url, "https://example.org/hook");
        assert_eq!(server.mods, [123, 456]);
        assert_eq!(server.mod_name(123), "Structures");
        assert_eq!((server.map.as_str(), server.rcon_port), ("Ragnarok_WP", 27020));
        let unchanged = server.clone();
        let bad = serde_json::json!({ "ServerPort": 80, "MaxBackups": 0, "WebhookURL": "http://example.org/hook", "ClusterID": " " });
        apply_manager_settings(&mut server, &bad);
        assert_eq!(server.port, unchanged.port, "a port that can't work is ignored");
        assert_eq!(
            server.max_backups, unchanged.max_backups,
            "zero would delete every automatic backup"
        );
        assert_eq!(server.webhook_url, unchanged.webhook_url, "only a secure link is taken");
        assert_eq!(server.cluster_id, unchanged.cluster_id, "an empty value doesn't wipe a real one");
        // An ASA server binds only its game port, so the top port works, and the console may share the
        // game port's number (TCP and UDP) or sit on the port above it.
        apply_manager_settings(&mut server, &serde_json::json!({ "ServerPort": 65535, "RconPort": 65535 }));
        assert_eq!((server.port, server.rcon_port), (65535, 65535));
        apply_manager_settings(&mut server, &serde_json::json!({ "ServerPort": 27509, "RconPort": 27510 }));
        assert_eq!((server.port, server.rcon_port), (27509, 27510));
    }

    #[test]
    fn finds_an_install_from_above_or_inside() {
        let root = std::env::temp_dir().join(format!("hub-find-{}", std::process::id()));
        let server = Server {
            folder: root.join("A").to_string_lossy().into_owned(),
            ..Server::default()
        };
        std::fs::create_dir_all(server.win64()).unwrap();
        std::fs::write(server.server_exe(), "").unwrap();
        assert_eq!(find_root(&root).unwrap(), root.join("A"));
        assert_eq!(find_root(&server.win64()).unwrap(), root.join("A"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn import_reads_existing_settings() {
        let root = std::env::temp_dir().join(format!("hub-import-{}", std::process::id()));
        let mut server = Server {
            folder: root.to_string_lossy().into_owned(),
            ..Server::default()
        };
        std::fs::create_dir_all(server.ini_dir()).unwrap();
        let text = "[ServerSettings]\nServerAdminPassword=abc\nRCONPort=27055\n[SessionSettings]\nSessionName=Old\n";
        std::fs::write(server.ini_dir().join("GameUserSettings.ini"), text).unwrap();
        import_settings(&mut server).unwrap();
        assert_eq!(server.rcon_password, "abc");
        assert_eq!(server.rcon_port, 27055);
        assert_eq!(server.session_name, "Old");
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod import_tests {
    use super::*;

    #[test]
    fn imported_settings_keep_the_schedule_and_convert_days() {
        let settings = serde_json::json!({
            "ServerMap": "Ragnarok_WP", "ServerPort": 7790, "RconPort": 27050, "MaxPlayers": 70, "NoBattleEye": false,
            "PlatformPC": true, "PlatformXbox": true, "StartAllIgnored": true,
            "DailyRestartScheduleEnabled": true, "DailyRestartHour": 5, "DailyRestartMinute": 30, "DailyRestartCount": 3,
            "AutoCalculateRestartTimes": false,
            "ManualRestartTimes": [{"id": "a", "time": "06:15:00"}, {"id": "b", "time": "01:00:00"}],
            "ScheduledDays": [true, true, false, false, false, false, false],
            "BackupsPeriodMinutes": 30, "CpuAffinity": [0, 2, 70], "CpuPriority": 128,
            "ServerWipesDay": 3, "ServerWipesPeriod": 2, "ServerWipesFrequency": 2, "NextWipeDate": "2030-05-17T04:00:00",
            "ShuttingDownRconCommandEnabled": true, "ShuttingDownRconCommand": "SaveWorld",
            "ScheduledMessages": [{"name": "CleanUp", "message": "Restart soon", "interval": "02:00:00", "daysMask": 96, "paused": true}]
        });
        let mut server = Server::default();
        apply_manager_settings(&mut server, &settings);
        assert_eq!(
            (server.map.as_str(), server.port, server.rcon_port, server.max_players),
            ("Ragnarok_WP", 7790, 27050, 70)
        );
        assert!(server.battleye && server.skip_multi && !server.custom_map);
        assert_eq!(server.platforms, ["PC", "XSX"]);
        assert_eq!(
            (server.restart_time.as_str(), server.restarts_per_day, server.backup_minutes),
            ("05:30", 3, 30)
        );
        assert_eq!(server.manual_times, ["01:00", "06:15"]);
        // Sunday and Monday ticked: Sunday is bit 64 here, Monday is 1.
        assert_eq!(server.restart_days, 65);
        assert_eq!(
            (server.cpu_mask, server.cpu_extra.as_slice(), server.priority),
            (0b101, &[70][..], 2)
        );
        assert_eq!(
            (
                server.wipe_day,
                server.wipe_weeks,
                server.wipe_frequency,
                server.next_wipe.as_deref()
            ),
            (3, false, 2, Some("2030-05-17"))
        );
        assert_eq!(server.shutdown_command, "SaveWorld");
        let message = &server.messages[0];
        assert_eq!(
            (
                message.text.as_str(),
                message.minutes,
                message.days,
                message.paused,
                message.name.as_str()
            ),
            ("Restart soon", 120, 96, true, "CleanUp")
        );
    }

    #[test]
    fn w1_an_imported_wipe_date_is_never_due_already() {
        let today = chrono::Local::now().date_naive().to_string();
        for date in [today.as_str(), "2026-01-01"] {
            let mut server = Server::default();
            apply_manager_settings(&mut server, &serde_json::json!({ "NextWipeDate": format!("{date}T04:00:00") }));
            assert!(server.next_wipe.unwrap() > today, "{date}");
        }
    }

    #[test]
    fn bad_values_leave_the_server_alone() {
        let settings = serde_json::json!({"ServerMap": "", "RconPort": 80, "MaxPlayers": 0, "ScheduledDays": [true], "DailyRestartHour": 24,
            "ScheduledMessages": [{"message": "x", "interval": "00:00:10"}, {"message": "", "interval": "01:00:00"}, {"message": "late", "useFixedTime": true, "interval": "25:00:00"}]});
        let mut server = Server::default();
        apply_manager_settings(&mut server, &settings);
        let fresh = Server::default();
        assert_eq!(
            (
                server.map.as_str(),
                server.rcon_port,
                server.max_players,
                server.restart_days,
                server.restart_time.as_str()
            ),
            (
                fresh.map.as_str(),
                fresh.rcon_port,
                fresh.max_players,
                fresh.restart_days,
                fresh.restart_time.as_str()
            )
        );
        assert_eq!(server.messages.len(), 1);
        assert_eq!(
            server.messages[0].minutes, 60,
            "an interval the other manager refuses goes back to an hour"
        );
        assert_eq!(
            imported_message(&serde_json::json!({"message": "m", "interval": "1.00:00:00"})).map(|m| m.minutes),
            Some(60)
        );
        assert_eq!(
            imported_message(&serde_json::json!({"message": "m", "interval": "23:59:00"})).map(|m| m.minutes),
            Some(1439)
        );
        let sent = |v: serde_json::Value| imported_message(&v).map(|m| (m.rcon, m.broadcast, m.text));
        assert_eq!(
            sent(serde_json::json!({"message": "a
b", "interval": "01:00:00"})),
            Some((false, false, "a b".into())),
            "chat by default, on one line"
        );
        assert_eq!(
            sent(serde_json::json!({"message": "SaveWorld", "interval": "01:00:00", "serverChat": false})),
            Some((true, false, "SaveWorld".into())),
            "neither is a command"
        );
    }
}
