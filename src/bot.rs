//! Discord bot: slash commands over the gateway. Commands are limited to server administrators.
use crate::config::{atomic_write, data_dir, Config, Server};
use crate::engine::{lock, After, BackupKind, Engine, Killed, Live, Outcome, State, LIST_MOVED, NO_PROCESS};
use crate::settings_file::store_ini_if;
use crate::webhooks::escape_markdown;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashSet, VecDeque};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tungstenite::{client_tls, Message};

const MEMBER_PAGE: usize = 1000;
const MEMBER_PAGES: usize = 5;
const API: &str = "https://discord.com/api/v10";
const GATEWAY: &str = "wss://gateway.discord.gg/?v=10&encoding=json";
const GATEWAY_HOST: &str = "gateway.discord.gg";
const CONNECT_LIMIT: Duration = Duration::from_secs(20);
/// Discord expires initial callbacks at three seconds. Don't keep a handler waiting or retry past that.
const CALLBACK_LIMIT: Duration = Duration::from_secs(2);
/// ureq starts the connect clock once the lookup is done, so the two together must end before `CALLBACK_LIMIT`.
const CALLBACK_RESOLVE: Duration = Duration::from_millis(900);
const CALLBACK_CONNECT: Duration = Duration::from_millis(1000);
const ADMINISTRATOR: u64 = 8;
const ATTACHMENT_HOST: &str = "https://cdn.discordapp.com/";
use crate::settings_file::MAX_INI_BYTES;
const BOUNDARY: &str = "ark-server-hub-boundary";
// View channels, send messages, embed links and read history.
const INVITE_PERMISSIONS: u64 = 84992;
const STATUS_EVERY: Duration = Duration::from_millis(20000);
/// Discord allows 25 fields in a message, and the last one is the player total.
const MAX_STATUS_SERVERS: usize = 24;
const MAX_SERVER_CHOICES: usize = 25;
const MAX_PRESET_CHOICES: usize = 20;
const MAX_REPLY_CHARS: usize = 1900;
const MAX_CHOICE_CHARS: usize = 100;
/// Typed before a server's name in the server option. Without it the option is a permanent id, so a
/// removed server's id can never be read as another server's name.
const NAME_PREFIX: &str = "name:";
const AUTOCOMPLETE: i32 = 4;
const CATEGORY_CHANNEL: i64 = 4;
const TEXT_CHANNELS: [i64; 2] = [0, 5];
/// Discord lets a slow reply be edited for 15 minutes.
const RETRY_FIRST: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(300);
/// A session that stayed up this long counts as healthy, so the next wait starts small again.
const STABLE_AFTER: Duration = Duration::from_secs(60);
/// The longest a rate limited call waits before its one retry, whatever Discord asks for.
const RETRY_AFTER_CAP: Duration = Duration::from_secs(10);
/// Commands handled at once. More than this get a "busy" answer instead of another thread.
const MAX_HANDLERS: usize = 8;
const RECENT_INTERACTIONS: usize = 1024;
/// Update results waited for at once, each on its own light thread rather than a command handler.
const MAX_UPDATE_WAITS: usize = 16;
static UPDATE_WAITS: AtomicUsize = AtomicUsize::new(0);
static HANDLERS: AtomicUsize = AtomicUsize::new(0);
static BUSY_REPLIES: AtomicUsize = AtomicUsize::new(0);
const UPDATE_REPLY_LIMIT: Duration = Duration::from_secs(14 * 60);
/// What a running server's update is given after its countdown, to save, stop and update, before its result
/// is worth waiting for in the reply.
const UPDATE_MARGIN: Duration = Duration::from_secs(5 * 60);
/// How often a wait for a queued update checks that it is still waiting or running.
const UPDATE_CHECK: Duration = Duration::from_secs(5);
/// Discord's embed limits, counted in UTF-16 units as Discord's own clients count them, which is
/// never fewer than characters. Going over any one rejects the whole message.
const MAX_FIELD_NAME: usize = 256;
const MAX_FIELD_VALUE: usize = 1024;
const MAX_EMBED_TEXT: usize = 6000;
const STATUS_TITLE: &str = "Server status";
/// Room kept on the total line for saying how many servers didn't fit.
const MORE_ROOM: usize = 48;
/// Counts gateway sessions as they start and end. A command keeps the number of the session that
/// received it and does nothing once that session is over, as the bot may have been switched off
/// or given another token meanwhile.
static SESSION: AtomicU64 = AtomicU64::new(0);
pub const COMMANDS: [&str; 16] = [
    "status",
    "start",
    "stop",
    "kill",
    "update",
    "rcon",
    "get_game_ini",
    "get_gus_ini",
    "set_game_ini",
    "set_gus_ini",
    "list",
    "help",
    "players",
    "saveworld",
    "fullbackup",
    "destroy",
];
const HELP: &str = "Commands, each with an optional server. Pick it from the list, or type name: and its name:\n/help - Show this list\n/list - List the servers and their state\n/status - Show every server\n/start, /stop, /kill, /update - Control a server\n/players - List the players connected to a server\n/saveworld - Save a server's world\n/fullbackup - Make a full backup zip of a server\n/destroy - Remove all untamed creatures on the map\n/rcon - Send an RCON command\n/get_game_ini, /get_gus_ini, /set_game_ini, /set_gus_ini - Download or replace the settings files";

fn commands(open: bool) -> Value {
    // Discord hides admin-only commands from everyone else, so grants need them visible.
    let visible = if open {
        Value::Null
    } else {
        Value::String(ADMINISTRATOR.to_string())
    };
    let server = json!({ "name": "server", "description": "Pick a server, or type name: and its name. Leave empty if you only have one.", "type": 3, "required": false, "autocomplete": true });
    let simple = |name: &str, description: &str| json!({ "name": name, "description": description, "options": [server], "default_member_permissions": visible });
    let upload = |name: &str, description: &str| {
        json!({ "name": name, "description": description, "default_member_permissions": visible,
            "options": [{ "name": "file", "description": "The new ini file", "type": 11, "required": true }, server] })
    };
    json!([
        { "name": "status", "description": "Show every server", "default_member_permissions": visible },
        simple("start", "Start a server"),
        simple("stop", "Gracefully stop a server"),
        simple("kill", "Force-stop a server"),
        simple("update", "Update a server; a running one is warned, saved, stopped, updated and restarted"),
        { "name": "list", "description": "List the servers and their state", "default_member_permissions": visible },
        { "name": "help", "description": "Show the available commands", "default_member_permissions": visible },
        simple("players", "Show the players connected to a server"),
        simple("saveworld", "Save a server's world"),
        simple("fullbackup", "Make a full backup of a server"),
        simple("destroy", "Remove all untamed creatures on the map"),
        simple("get_game_ini", "Download Game.ini"),
        simple("get_gus_ini", "Download GameUserSettings.ini"),
        upload("set_game_ini", "Replace Game.ini"),
        upload("set_gus_ini", "Replace GameUserSettings.ini"),
        {
            "name": "rcon",
            "description": "Send an RCON command",
            "default_member_permissions": visible,
            "options": [
                server,
                { "name": "preset", "description": "A saved command, or type your own", "type": 3, "required": false, "autocomplete": true },
                { "name": "parameters", "description": "Added after the preset", "type": 3, "required": false },
                { "name": "raw", "description": "The whole command. Used instead of the preset.", "type": 3, "required": false }
            ]
        }
    ])
}

/// Administrator is checked per Discord server, and anyone can add a public bot to their own.
/// So commands only count from the one server the user named.
fn from_my_server(interaction: &Value, config: &Config) -> Result<(), &'static str> {
    if config.bot_guild.trim().is_empty() {
        return Err("Enter your Discord server ID in the app first, under App settings, Discord bot.");
    }
    if interaction["guild_id"].as_str() != Some(config.bot_guild.trim()) {
        return Err("This bot only takes commands from its own Discord server.");
    }
    Ok(())
}

fn is_admin(interaction: &Value) -> bool {
    interaction["member"]["permissions"]
        .as_str()
        .and_then(|p| p.parse::<u64>().ok())
        .is_some_and(|p| p & ADMINISTRATOR != 0)
}

/// Administrators can do everything; others need the command granted to their role or to them.
fn allowed(interaction: &Value, command: &str, config: &Config) -> bool {
    if is_admin(interaction) {
        return true;
    }
    let Some(grant) = config.bot_permissions.get(command) else {
        return false;
    };
    let member = &interaction["member"];
    let user = member["user"]["id"].as_str().unwrap_or_default();
    let roles = member["roles"].as_array().map_or(&[][..], Vec::as_slice);
    (!user.is_empty() && grant.users.iter().any(|u| u == user))
        || roles
            .iter()
            .filter_map(Value::as_str)
            .filter(|r| !r.is_empty())
            .any(|r| grant.roles.iter().any(|g| g == r))
}

/// What a server is called in Discord.
fn label(server: &Server, config: &Config) -> String {
    let folder = server.folder_name();
    if folder.is_empty() {
        server.name.clone()
    } else if config.bot_folder_and_name {
        format!("[{folder}] {}", server.name)
    } else if config.bot_folder_names {
        folder
    } else {
        server.name.clone()
    }
}

fn status_icon(live: &Live) -> &'static str {
    if live.not_responding {
        return "\u{1F7E3}";
    }
    match live.state {
        State::Running => "\u{1F7E2}",
        State::Stopped => "\u{1F534}",
        State::Updating | State::Installing => "\u{1F535}",
        _ => "\u{1F7E0}",
    }
}

/// Never blank: Discord rejects a field with no value, and with it the whole board.
fn status_detail(server: &Server, live: &Live) -> String {
    match &live.job {
        Some(job) => {
            let phase = if job.phase.trim().is_empty() {
                live.state.label().to_string()
            } else {
                job.phase.clone()
            };
            job.percent
                .map_or_else(|| phase.clone(), |percent| format!("{phase} {percent:.0}%"))
        }
        None if live.update_available => format!(
            "{} - {}/{} (update available)",
            live.state.label(),
            live.players.len(),
            server.max_players
        ),
        None => format!("{} - {}/{}", live.state.label(), live.players.len(), server.max_players),
    }
}

/// The length Discord measures.
fn discord_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `text` cut to `limit` as Discord measures it, ending in an ellipsis when anything was cut.
fn clip(text: &str, limit: usize) -> String {
    if discord_len(text) <= limit {
        return text.to_string();
    }
    let mut out = String::new();
    let mut size = 0;
    for c in text.chars() {
        if size + c.len_utf16() + 1 > limit {
            break;
        }
        size += c.len_utf16();
        out.push(c);
    }
    out.push('\u{2026}');
    out
}

/// One field per server, then the total. Each field and the whole embed stay inside Discord's
/// limits, as one long name would otherwise take the whole board offline; servers that don't fit
/// are counted on the total line instead.
fn status_fields(config: &Config, live: &[Live]) -> Vec<Value> {
    // In the app's tab order, as the web page lists them, so the same servers are cut off when there are too many.
    let shown: Vec<(&Server, &Live)> = config
        .tab_order()
        .into_iter()
        .filter_map(|i| Some((config.servers.get(i)?, live.get(i)?)))
        .filter(|(s, _)| !s.hide_from_status)
        .collect();
    if shown.is_empty() {
        return Vec::new();
    }
    let online: usize = shown.iter().map(|(_, l)| l.players.len()).sum();
    let capacity: u64 = shown.iter().map(|(s, _)| u64::from(s.max_players)).sum();
    let (total_name, total) = ("\u{200B}", format!("Total Players Online: {online}/{capacity}"));
    let mut room = MAX_EMBED_TEXT
        .saturating_sub(discord_len(STATUS_TITLE))
        .saturating_sub(discord_len(total_name))
        .saturating_sub(discord_len(&total))
        .saturating_sub(MORE_ROOM);
    let mut fields: Vec<Value> = Vec::new();
    for (server, entry) in shown.iter().take(MAX_STATUS_SERVERS) {
        let version = if server.ark_version.is_empty() {
            String::new()
        } else {
            format!(" v{}", server.ark_version)
        };
        let name = clip(
            &format!("{} {}{version}", status_icon(entry), label(server, config)),
            MAX_FIELD_NAME,
        );
        let value = clip(&status_detail(server, entry), MAX_FIELD_VALUE);
        let size = discord_len(&name) + discord_len(&value);
        if size > room {
            break;
        }
        room -= size;
        fields.push(json!({ "name": name, "value": value }));
    }
    let left_out = shown.len() - fields.len();
    let total = if left_out == 0 {
        total
    } else {
        format!("{total}\n...and {left_out} more not shown")
    };
    fields.push(json!({ "name": total_name, "value": total }));
    fields
}

fn status_embed(engine: &Engine) -> Value {
    let config = engine.config();
    let live = engine.live();
    let fields = status_fields(&config, &live);
    let time = chrono::Local::now().to_rfc3339();
    if fields.is_empty() {
        return json!({ "title": STATUS_TITLE, "description": "No servers yet.", "color": 3447003, "timestamp": time });
    }
    json!({ "title": STATUS_TITLE, "fields": fields, "color": 3447003, "timestamp": time })
}

/// The status message, remembered so a reconnect edits it instead of posting another.
#[derive(Default, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default)]
struct Board {
    channel: String,
    message: String,
    /// The bot account that posted it, as only that account can edit or delete it.
    app: String,
    /// Sent with a post that may have been accepted without its answer arriving, so the next try gets that
    /// message back from Discord instead of making a second one. Cleared once a post's answer is read.
    nonce: String,
    /// What the message shows, without its time, and when it was last sent, so an unchanged board isn't edited every few seconds.
    #[serde(skip)]
    shown: Option<(Value, Instant)>,
}

/// An unchanged board is still sent this often, so the time on it doesn't go stale.
const STATUS_REFRESH: Duration = Duration::from_secs(300);

/// The embed as the people reading it see it, without the time it was made.
fn unstamped(embed: &Value) -> Value {
    let mut shown = embed.clone();
    if let Some(fields) = shown.as_object_mut() {
        fields.remove("timestamp");
    }
    shown
}

/// A post's body. The nonce is one Discord checks for among recent messages from this bot, so
/// a post whose answer was lost and is sent again returns the first message.
fn post_body(embed: &Value, nonce: &str) -> Value {
    json!({ "embeds": [embed], "nonce": nonce, "enforce_nonce": true })
}

/// The one record of the status message. A reconnect gets a new session, but an old status
/// thread may still be posting, so every session shares this and updates take turns.
fn shared_board() -> &'static Mutex<Board> {
    static BOARD: std::sync::OnceLock<Mutex<Board>> = std::sync::OnceLock::new();
    BOARD.get_or_init(|| Mutex::new(load_board()))
}

fn board_file() -> PathBuf {
    data_dir().join("status_board.json")
}

/// Writes a line to the app's log. Never put a token, password or web link in one.
fn say(line: &str) {
    crate::engine::write_app_log("Discord bot", line);
}

/// As `say`, but the same line is written at most once every 10 minutes, for failures that repeat on a timer or a reconnect loop.
fn say_rarely(line: &str) {
    static SAID: Mutex<Vec<(String, Instant)>> = Mutex::new(Vec::new());
    {
        let mut said = lock(&SAID);
        let now = Instant::now();
        said.retain(|(_, at)| now.duration_since(*at) < Duration::from_secs(600));
        if said.iter().any(|(old, _)| old == line) {
            return;
        }
        if said.len() >= 32 {
            said.remove(0);
        }
        said.push((line.to_string(), now));
    }
    say(line);
}

fn load_board() -> Board {
    let text = match std::fs::read_to_string(board_file()) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Board::default(),
        Err(error) => {
            say_rarely(&format!(
                "The status board file {} couldn't be read: {error}",
                board_file().display()
            ));
            return Board::default();
        }
    };
    serde_json::from_str(&text).unwrap_or_else(|error| {
        say_rarely(&format!(
            "The status board file {} isn't readable, so it starts again: {error}",
            board_file().display()
        ));
        Board::default()
    })
}

fn save_board(board: &Board) {
    if let Ok(text) = serde_json::to_string(board) {
        if let Err(error) = std::fs::create_dir_all(data_dir()).and_then(|()| atomic_write(&board_file(), text.as_bytes())) {
            say_rarely(&format!(
                "The status board file {} couldn't be saved: {error}",
                board_file().display()
            ));
        }
    }
}

/// Removes the status message and forgets it. A failure that may pass, such as no network, keeps
/// it so the next attempt tries again; a message that is gone, or that this bot isn't allowed to
/// touch, can never be deleted, so it is forgotten either way. Returns whether it was forgotten.
fn delete_board(token: &str, board: &mut Board) -> bool {
    if valid_snowflake(&board.channel) && valid_snowflake(&board.message) {
        let url = format!("{API}/channels/{}/messages/{}", board.channel, board.message);
        match crate::net::http()
            .delete(&url)
            .header("Authorization", &format!("Bot {token}"))
            .call()
        {
            // Already gone, which is what was wanted.
            Ok(_) | Err(ureq::Error::StatusCode(404 | 403)) => {}
            Err(error) => {
                say_rarely(&format!(
                    "The old status message couldn't be deleted: {}",
                    crate::net::plain_error(&error)
                ));
                return false;
            }
        }
    }
    *board = Board::default();
    save_board(board);
    true
}

/// Set while closing, so the status loop doesn't post a fresh message as the old one goes.
static CLOSING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Removes the dashboard message on exit so the channel doesn't show stale server status.
/// Waits at most three seconds so a slow network can't hold the app open.
pub fn on_exit(engine: &Engine) {
    CLOSING.store(true, std::sync::atomic::Ordering::Relaxed);
    let token = engine.config().discord_token.clone();
    if token.is_empty() {
        return;
    }
    let (done, wait) = std::sync::mpsc::channel();
    if std::thread::Builder::new()
        .spawn(move || {
            // Waits for a status update still in flight, so the message it posts is the one removed.
            let mut board = lock(shared_board());
            if !board.message.is_empty() {
                delete_board(&token, &mut board);
            }
            let _ = done.send(());
        })
        .is_ok()
    {
        let _ = wait.recv_timeout(Duration::from_secs(3));
    }
}

/// Edits the status message, posting a new one the first time or if the old one was deleted. `api` is `API` outside tests.
fn update_status(client: &ureq::Agent, api: &str, token: &str, engine: &Engine, board: &mut Board) {
    if CLOSING.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let channel = engine.config().status_channel.trim().to_string();
    let app = lock(&engine.bot_app_id).clone();
    if !board.message.is_empty() && !app.is_empty() {
        if board.app.is_empty() {
            board.app.clone_from(&app); // saved before bots were told apart
        } else if board.app != app {
            // Another bot posted it, and this one can't edit or delete it.
            *board = Board::default();
            save_board(board);
        }
    }
    if board.channel != channel && !board.message.is_empty() && !delete_board(token, board) {
        return; // still there, so try again next time
    }
    if !valid_snowflake(&channel) {
        return;
    }
    let embed = status_embed(engine);
    let content = unstamped(&embed);
    let body = json!({ "embeds": [embed.clone()] });
    let auth = format!("Bot {token}");
    if valid_snowflake(&board.message) {
        if board
            .shown
            .as_ref()
            .is_some_and(|(shown, at)| *shown == content && at.elapsed() < STATUS_REFRESH)
        {
            return; // nothing on it changed
        }
        let url = format!("{api}/channels/{channel}/messages/{}", board.message);
        match with_retry(|| {
            client
                .patch(&url)
                .header("Authorization", &auth)
                .config()
                .http_status_as_error(false)
                .build()
                .send_json(&body)
        }) {
            Err(ureq::Error::StatusCode(404 | 403)) => {} // deleted or not ours, so post a new one
            Err(error) => {
                say_rarely(&format!(
                    "The status message couldn't be updated: {}",
                    crate::net::plain_error(&error)
                ));
                return;
            }
            Ok(_) => {
                board.shown = Some((content, Instant::now()));
                return;
            }
        }
    }
    let url = format!("{api}/channels/{channel}/messages");
    // With a nonce sent before, Discord may hand back the message made then, "and no new message will be created"
    // (https://docs.discord.com/developers/resources/message#create-message), so what it shows isn't known.
    let first_try = board.nonce.is_empty();
    if first_try {
        board.nonce = format!("ash{:x}", chrono::Utc::now().timestamp_millis());
    }
    let body = post_body(&embed, &board.nonce);
    let posted: Option<Value> = match with_retry(|| {
        client
            .post(&url)
            .header("Authorization", &auth)
            .config()
            .http_status_as_error(false)
            .build()
            .send_json(&body)
    }) {
        Ok(mut response) => response
            .body_mut()
            .with_config()
            .limit(64 * 1024)
            .read_json()
            .map_err(|error| {
                say_rarely(&format!(
                    "The status message was posted but Discord's answer couldn't be read: {}",
                    crate::net::plain_error(&error)
                ))
            })
            .ok(),
        Err(error) => {
            say_rarely(&format!(
                "The status message couldn't be posted: {}",
                crate::net::plain_error(&error)
            ));
            None
        }
    };
    board.channel = channel;
    board.app = app;
    board.message = posted.and_then(|p| p["id"].as_str().map(str::to_string)).unwrap_or_default();
    // Kept while the answer is missing, so the next post is recognised as this one.
    if !board.message.is_empty() {
        board.nonce.clear();
        board.shown = first_try.then(|| (content, Instant::now()));
    }
    save_board(board);
}

fn option<'a>(interaction: &'a Value, name: &str) -> Option<&'a Value> {
    interaction["data"]["options"]
        .as_array()?
        .iter()
        .find(|o| o["name"] == name)
        .map(|o| &o["value"])
}

enum Reply {
    Text(String),
    File(&'static str, Vec<u8>),
    /// A first answer now, then the reply is changed to what the work returns once it ends. The work
    /// runs on its own thread, so a long wait never holds a command handler.
    Later(String, UpdateFollowup),
}

struct UpdateFollowup {
    flight: Flight,
    wait: Box<dyn FnOnce() -> String + Send>,
}

impl UpdateFollowup {
    fn deliver(self, send: impl FnOnce(&str)) {
        let Self { flight: _flight, wait } = self;
        send(&wait());
    }
}

impl From<String> for Reply {
    fn from(text: String) -> Self {
        Reply::Text(text)
    }
}

impl From<&str> for Reply {
    fn from(text: &str) -> Self {
        Reply::Text(text.to_string())
    }
}

/// Replaces an ini with an uploaded attachment. Only Discord's own file host is trusted.
fn replace_ini(
    interaction: &Value,
    engine: &Arc<Engine>,
    chosen: &Server,
    file: &str,
    commit: impl Fn() -> Result<(), String>,
) -> Result<String, String> {
    let id = option(interaction, "file").and_then(Value::as_str).ok_or("No file attached")?;
    let url = interaction["data"]["resolved"]["attachments"][id]["url"]
        .as_str()
        .ok_or("No file attached")?;
    if !url.starts_with(ATTACHMENT_HOST) {
        return Err("That file did not come from Discord".into());
    }
    if interaction["data"]["resolved"]["attachments"][id]["size"]
        .as_u64()
        .is_some_and(|size| size > MAX_INI_BYTES)
    {
        return Err(ini_too_large(file));
    }
    let text = ini_upload_text(&fetch_ini(url, file)?).map_err(|why| format!("{file} was not replaced: {why}"))?;
    store_upload(interaction, engine, chosen, file, &text, commit)
}

/// Only a Discord administrator may change passwords, private links and the admin list with an upload. A role that
/// was given the command may change everything else in the file.
fn store_upload(
    interaction: &Value,
    engine: &Arc<Engine>,
    chosen: &Server,
    file: &str,
    text: &str,
    commit: impl Fn() -> Result<(), String>,
) -> Result<String, String> {
    // The names of settings it replaced are the file's own words.
    store_ini_if(engine, chosen, file, text, is_admin(interaction), commit).map(|done| escape_markdown(&done))
}

fn ini_too_large(file: &str) -> String {
    format!(
        "{file} was not replaced: that file is larger than {} KB, the most an ini upload can be",
        MAX_INI_BYTES / 1024
    )
}

/// The attachment's address carries a signature, so only a plain reason is passed on.
fn fetch_ini(url: &str, file: &str) -> Result<Vec<u8>, String> {
    fetch_ini_with(crate::net::http(), url, file)
}

fn fetch_ini_with(client: &ureq::Agent, url: &str, file: &str) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut response = client
        .get(url)
        .config()
        .max_redirects(0)
        .build()
        .call()
        .map_err(|e| crate::net::plain_error(&e))?;
    if response.status().as_u16() >= 300 {
        return Err("Discord redirected that download".into());
    }
    let mut bytes = Vec::new();
    // ureq's own limit counts what arrives, before any gzip is unpacked (its body/mod.rs), so what comes out is counted here.
    response
        .body_mut()
        .as_reader()
        .take(MAX_INI_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| crate::net::plain_error(&ureq::Error::from(e)))?;
    if bytes.len() as u64 > MAX_INI_BYTES {
        Err(ini_too_large(file))
    } else {
        Ok(bytes)
    }
}

/// An upload as text, as the game reads a settings file: UTF-8 or UTF-16, with or without a byte order mark.
fn ini_upload_text(bytes: &[u8]) -> Result<String, String> {
    crate::ini::decode_checked(bytes).map_err(|_| "it isn't text the game can read (save it as UTF-8)".to_string())
}

/// Writes an uploaded ini the way the desktop saves a whole file: a running game rewrites its files on
/// exit, so the text is also queued for the next start, and anything older waiting for this file is dropped.
#[cfg(test)]
fn store_ini(engine: &Arc<Engine>, chosen: &Server, file: &str, text: &str) -> Result<String, String> {
    store_ini_if(engine, chosen, file, text, true, || Ok(()))
}

fn read_ini(engine: &Arc<Engine>, index: usize, expected: &str, file: &'static str) -> Reply {
    let Some(server) = engine.server(index).filter(|s| s.endpoint == expected) else {
        return LIST_MOVED.into();
    };
    match crate::settings_file::read_ini(&server, file) {
        // A missing file reads as empty, and Discord may refuse a zero-byte attachment.
        Ok(text) if text.trim().is_empty() => Reply::Text(format!("{file} doesn't exist yet for this server, or is empty.")),
        Ok(text) => Reply::File(file, text.into_bytes()),
        Err(reason) => Reply::Text(reason),
    }
}

/// The server someone asked for, by any of its names. One server needs no asking.
fn find_server(config: &Config, wanted: Option<&str>) -> Result<usize, String> {
    let Some(wanted) = wanted.map(str::trim).filter(|w| !w.is_empty()) else {
        return match config.servers.len() {
            0 => Err("No servers yet.".into()),
            1 => Ok(0),
            _ => Err("You have several servers, so pick one with the server option.".into()),
        };
    };
    // Anything but a name asked for as one is an id: a picked choice carries the permanent id, and an
    // id that is gone, whatever form it had, must never reach a server that happens to be called that.
    // An exact id comes first, even one kept from an older version that happens to start with the
    // name prefix, so it is never read as another server's name.
    if let Some(index) = config
        .servers
        .iter()
        .position(|server| !server.endpoint.is_empty() && server.endpoint == wanted)
    {
        return Ok(index);
    }
    let Some(wanted) = wanted.strip_prefix(NAME_PREFIX).map(str::trim) else {
        return config
            .servers
            .iter()
            .position(|server| server.endpoint == wanted)
            .ok_or_else(|| format!("No server has that id. Pick the server from the list, or type {NAME_PREFIX} and its name."));
    };
    let same = |server: &Server| {
        [
            label(server, config),
            server.name.clone(),
            server.session_name.clone(),
            server.folder_name(),
        ]
        .iter()
        .any(|name| name.eq_ignore_ascii_case(wanted))
    };
    let found: Vec<usize> = config
        .servers
        .iter()
        .enumerate()
        .filter(|(_, server)| same(server))
        .map(|(i, _)| i)
        .collect();
    match found[..] {
        [index] => Ok(index),
        [] => Err(format!("No server is called {wanted}.")),
        _ => Err(format!("More than one server is called {wanted}.")),
    }
}

/// Discord throws away the whole list if one choice is empty or too long.
fn fits_a_choice(text: &str) -> bool {
    !text.trim().is_empty() && text.chars().count() <= MAX_CHOICE_CHARS
}

/// Each choice shows the server's name and sends its permanent id, so a list that changes before
/// the command runs can't turn the choice into another server.
fn server_choices(config: &Config, typed: &str) -> Vec<Value> {
    let typed = typed.to_lowercase();
    let choices = config.servers.iter().map(|server| {
        let name = label(server, config);
        let id = &server.endpoint;
        let value = if id.is_empty() || id.chars().count() > MAX_CHOICE_CHARS {
            format!("{NAME_PREFIX}{name}")
        } else {
            id.clone()
        };
        (name, value)
    });
    // Both the name shown and the value sent must fit, or Discord drops the whole list.
    choices
        .filter(|(name, value)| fits_a_choice(name) && fits_a_choice(value) && name.to_lowercase().contains(&typed))
        .take(MAX_SERVER_CHOICES)
        .map(|(name, value)| json!({ "name": name, "value": value }))
        .collect()
}

/// Saved commands that match, with what was typed offered too so anything can be sent.
fn preset_choices(config: &Config, typed: &str) -> Vec<Value> {
    let term = typed.to_lowercase();
    let saved = config
        .rcon_commands
        .iter()
        .filter(|command| fits_a_choice(command) && command.to_lowercase().contains(&term))
        .take(MAX_PRESET_CHOICES);
    let mut choices: Vec<Value> = saved.map(|command| json!({ "name": command, "value": command })).collect();
    if choices.is_empty() && fits_a_choice(typed) {
        choices.push(json!({ "name": typed, "value": typed }));
    }
    choices
}

/// `raw` wins. Otherwise the preset, with any parameters after it.
fn rcon_text(preset: Option<&str>, parameters: Option<&str>, raw: Option<&str>) -> Option<String> {
    let filled = |text: Option<&str>| text.map(str::trim).filter(|t| !t.is_empty()).map(str::to_string);
    filled(raw).or_else(|| {
        let preset = filled(preset)?;
        Some(filled(parameters).map_or_else(|| preset.clone(), |extra| format!("{preset} {extra}")))
    })
}

/// A reason this person can't use a command, if there is one.
fn refusal(interaction: &Value, command: &str, config: &Config) -> Option<String> {
    if let Err(reason) = from_my_server(interaction, config) {
        return Some(reason.to_string());
    }
    (!allowed(interaction, command, config)).then(|| "You don't have permission to use this command.".to_string())
}

/// The gateway session a command came in on, and the token that session used.
#[derive(Clone, Debug)]
struct Session {
    number: u64,
    token: String,
}

const SESSION_OVER: &str = "The bot was switched off or reconnected before this could run, so nothing was done.";

/// Why a command must not change anything now: the session that received it has ended, the bot was
/// switched off or given another token since, or this person may no longer use the command. Checked
/// right before each side effect, as a command can wait on Discord for a while after it arrives.
fn may_commit(interaction: &Value, command: &str, engine: &Engine, session: &Session) -> Result<(), String> {
    authorize(interaction, command, &engine.config(), session)
}

/// Check the same settings snapshot used to read server names or saved commands.
fn authorize(interaction: &Value, command: &str, config: &Config, session: &Session) -> Result<(), String> {
    if SESSION.load(std::sync::atomic::Ordering::SeqCst) != session.number || !config.bot_enabled || config.discord_token != session.token {
        return Err(SESSION_OVER.into());
    }
    refusal(interaction, command, config).map_or(Ok(()), Err)
}

/// Offers choices as someone types. Nothing is offered to people who can't use the command.
fn autocomplete_choices(interaction: &Value, config: &Config, session: &Session) -> Vec<Value> {
    let command = interaction["data"]["name"].as_str().unwrap_or("");
    if authorize(interaction, command, config, session).is_err() {
        return Vec::new();
    }
    let options = interaction["data"]["options"].as_array().map_or(&[][..], Vec::as_slice);
    let focused = options.iter().find(|option| option["focused"] == true);
    let typed = focused.and_then(|option| option["value"].as_str()).unwrap_or("");
    match focused.and_then(|option| option["name"].as_str()) {
        Some("preset") if command == "rcon" => preset_choices(config, typed),
        Some("server") => server_choices(config, typed),
        _ => Vec::new(),
    }
}

fn autocomplete(interaction: &Value, engine: &Engine, session: &Session) {
    let Some(url) = callback_url(interaction) else { return };
    let choices = autocomplete_choices(interaction, &engine.config(), session);
    let _ = post_callback(&url, &json!({ "type": 8, "data": { "choices": choices } }));
}

/// A slot for an in-flight reply, released on drop.
struct Flight(&'static AtomicUsize);

fn enter(counter: &'static AtomicUsize, max: usize) -> Option<Flight> {
    if counter.fetch_add(1, Ordering::AcqRel) >= max {
        counter.fetch_sub(1, Ordering::AcqRel);
        return None;
    }
    Some(Flight(counter))
}

impl Drop for Flight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn update_result(ok: bool) -> String {
    if ok {
        "Update finished."
    } else {
        "The update didn't finish. Check the console in the app."
    }
    .into()
}

/// Waits for the update this command started to end, for the reply to say how it went. The job
/// itself sends its result, so one that ends at once is heard about as well as a long one.
fn wait_for_update(result: &std::sync::mpsc::Receiver<bool>, limit: Duration) -> String {
    match result.recv_timeout(limit) {
        Ok(ok) => update_result(ok),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => "The update is still running. Check the app for the result.".into(),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => "The update stopped unexpectedly. Check the console in the app.".into(),
    }
}

/// What Discord is told about an update it asked for.
/// The wait for the result runs after the first answer, on a thread of its own, and only so many
/// at once; past that the first answer points to the app instead.
fn update_reply(engine: &Arc<Engine>, index: usize, expected: &str) -> Answered {
    let (done, result) = std::sync::mpsc::channel();
    let started = match engine.update_as(index, Some(expected), false, Some(done)) {
        Ok(Outcome::Started) => true,
        Ok(Outcome::Queued) => false,
        Ok(Outcome::Completed(text)) => return Ok(text.into()),
        Err(why) => return Err(why.into()),
    };
    let first = if started {
        "Update started."
    } else {
        "The update is waiting behind another one."
    };
    let Some(flight) = enter(&UPDATE_WAITS, MAX_UPDATE_WAITS) else {
        return Ok(format!("{first} Check the app for the result.").into());
    };
    let (engine, expected) = (engine.clone(), expected.to_string());
    Ok(Reply::Later(
        format!("{first} This message will show the result."),
        UpdateFollowup {
            flight,
            wait: Box::new(move || {
                if started {
                    wait_for_update(&result, UPDATE_REPLY_LIMIT)
                } else {
                    wait_for_queued_update(&engine, &expected, &result)
                }
            }),
        },
    ))
}

/// What Discord is told about an update of a running server: the countdown, then how the update ended.
fn running_update_reply(engine: &Arc<Engine>, index: usize, expected: &str) -> Answered {
    let (done, result) = std::sync::mpsc::channel();
    let (minutes, also) = engine.update_running_as(index, expected, None, false, Some(done))?;
    let mut first = match minutes {
        0 => "Updating now: the server saves, stops, updates and starts again.".to_string(),
        1 => "Players get a 1-minute warning, then the server saves, stops, updates and starts again. Cancel the countdown in the app to call it off.".to_string(),
        m => format!("Players get a {m}-minute warning, then the server saves, stops, updates and starts again. Cancel the countdown in the app to call it off."),
    };
    match also.len() {
        0 => {}
        1 => first.push_str(&format!(" {} shares its install and restarts with it.", also[0])),
        _ => first.push_str(&format!(" {} share its install and restart with it.", also.join(", "))),
    }
    // A countdown this long leaves too little of the time Discord gives a reply for the update itself.
    let fits = Duration::from_secs(u64::from(minutes) * 60) + UPDATE_MARGIN <= UPDATE_REPLY_LIMIT;
    let Some(flight) = enter(&UPDATE_WAITS, MAX_UPDATE_WAITS).filter(|_| fits) else {
        return Ok(format!("{first} Check the app for the result.").into());
    };
    Ok(Reply::Later(
        format!("{first} This message will show the result."),
        UpdateFollowup {
            flight,
            wait: Box::new(move || running_update_result(&result, UPDATE_REPLY_LIMIT)),
        },
    ))
}

/// How an update of a running server ended. It begins only after the countdown and the stop, so no answer
/// in time doesn't mean it is running, and an end without one means it never began.
fn running_update_result(result: &std::sync::mpsc::Receiver<bool>, limit: Duration) -> String {
    match result.recv_timeout(limit) {
        Ok(ok) => update_result(ok),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => "The update hasn't finished yet. Check the app for the result.".into(),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            "The update didn't happen: it was called off before it began. Check the console in the app.".into()
        }
    }
}

/// A world save asked for from Discord: the first answer says it was asked for, and is changed to say whether
/// the world reached the disk.
fn save_reply(engine: &Arc<Engine>, index: usize, expected: &str, name: &str) -> Answered {
    let result = match engine.active_run(index, expected).and_then(|run| engine.request_world_save(run)) {
        Ok(result) => result,
        Err(error) => return Err(format!("Could not request a world save for {name}: {error}").into()),
    };
    let first = format!("Save requested for {name}.");
    let Some(flight) = enter(&UPDATE_WAITS, MAX_UPDATE_WAITS) else {
        return Ok(format!("{first} Wait for disk confirmation in the app before copying or stopping the world.").into());
    };
    let name = name.to_string();
    Ok(Reply::Later(
        format!("{first} This message will say when it is on disk."),
        UpdateFollowup {
            flight,
            wait: Box::new(move || {
                match result.recv_timeout(UPDATE_REPLY_LIMIT) {
            Ok(Ok(())) => format!("World saved for {name}, confirmed on disk."),
            Ok(Err(waited)) => format!("The world save for {name} was NOT confirmed on disk within {waited} s. Don't copy or stop the world on it; check the console in the app."),
            Err(_) => format!("The world save for {name} could not be followed. Check the console in the app."),
        }
            }),
        },
    ))
}

/// As `wait_for_update`, for an update that waits its turn. The queue may drop it without running
/// it, so a wait that sees no update waiting or running twice in a row says so instead of hanging on.
fn wait_for_queued_update(engine: &Engine, expected: &str, result: &std::sync::mpsc::Receiver<bool>) -> String {
    let began = Instant::now();
    let mut idle = 0;
    while began.elapsed() < UPDATE_REPLY_LIMIT {
        match result.recv_timeout(UPDATE_CHECK) {
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Ok(ok) => return update_result(ok),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return "The update was called off before it ran. Check the app.".into()
            }
        }
        idle = if engine.update_pending(expected) { 0 } else { idle + 1 };
        if idle >= 2 {
            return match result.try_recv() {
                Ok(ok) => update_result(ok),
                Err(_) => "The update was called off before it ran. Check the app.".into(),
            };
        }
    }
    "The update is still waiting or running. Check the app for the result.".into()
}

/// List each player's name and account ID in roster order. A name is the player's own text, so it is shown as typed
/// and can't become a link or other formatting, or turn round the ID behind it with a hidden mark.
fn players_text(name: &str, reply: &str, complete: bool) -> String {
    let lines: Vec<String> = crate::logwatch::players(reply)
        .iter()
        .enumerate()
        .map(|(i, p)| {
            format!(
                "{i}: {} ({})",
                escape_markdown(&crate::ipc::strip_marks(&p.name)),
                escape_markdown(&p.id)
            )
        })
        .collect();
    let name = clip(name, MAX_REPLY_CHARS - 120);
    let qualifier = if complete { "" } else { " (partial reply)" };
    let mut text = format!("Players online — {name}{qualifier}");
    if lines.is_empty() {
        text.push_str(if complete {
            "\nThe server is empty."
        } else {
            "\nThe player count could not be confirmed."
        });
    }
    // Whole lines only, so a long list never ends in half a name. The last line says how many are left out.
    let mut size = discord_len(&text);
    for (shown, line) in lines.iter().enumerate() {
        let after = size + 1 + discord_len(line);
        let room = if shown + 1 == lines.len() { 0 } else { 32 };
        if after + room > MAX_REPLY_CHARS {
            text.push_str(&format!("\n...and {} more", lines.len() - shown));
            break;
        }
        text.push('\n');
        text.push_str(line);
        size = after;
    }
    text
}

/// The console's reply, shown as it came: it can hold names and chat that players wrote.
fn console_text(reply: crate::rcon::Answer) -> String {
    if reply.complete && reply.text.trim().is_empty() {
        return "Sent. The server had no reply.".into();
    }
    let prefix = if reply.complete {
        ""
    } else {
        "Sent. The console reply may be incomplete.\n"
    };
    const CUT: &str = "\n[Display truncated]";
    let shown = escape_markdown(&reply.text);
    let (text, cut) = crate::webhooks::discord_text(&shown, MAX_REPLY_CHARS - prefix.len(), CUT);
    match text.strip_suffix(CUT).filter(|_| cut) {
        // Cut between a backslash and what it escapes, which would leave the backslash to be seen.
        Some(kept) if (kept.len() - kept.trim_end_matches('\\').len()) % 2 == 1 => format!("{prefix}{}{CUT}", &kept[..kept.len() - 1]),
        _ => format!("{prefix}{text}"),
    }
}

/// Check the selected server still matches the request before using its active run.
fn running_server_command(engine: &Arc<Engine>, index: usize, expected: &str, command: &str) -> Answered {
    let Some(server) = engine.server(index).filter(|s| s.endpoint == expected) else {
        return Err(LIST_MOVED.into());
    };
    let name = label(&server, &engine.config());
    // Keep the friendly error for stopped profiles; console work must also capture its actual run.
    match engine.running_as(index, expected) {
        Err(why) if why == LIST_MOVED => return Err(why.into()),
        Err(_) => return Err(format!("Start {name} before using this command.").into()),
        Ok(()) => {}
    }
    let active = || engine.active_run(index, expected);
    match command {
        "players" => match active().and_then(|run| engine.rcon_kept(&run, "ListPlayers")) {
            Ok(reply) => Ok(players_text(&name, &reply.text, reply.complete)),
            Err(error) => Err(format!("Could not read the roster for {name}. {error}")),
        },
        "saveworld" => return save_reply(engine, index, expected, &name),
        // An operator's full backup takes every save file and is kept until deleted by hand.
        "fullbackup" => match engine.backup_as(index, Some(expected), BackupKind::Full) {
            Ok(_) => Ok(format!("Full backup started for {name}.")),
            Err(why) => Err(why),
        },
        _ => match engine.clear_wild_dinos_as(index, expected) {
            Ok(()) => Ok(format!(
                "Backup started for {name}. The wild dinos will only be cleared if it succeeds."
            )),
            Err(why) if why == crate::supervise::NOT_RUNNING => Err(format!("Start {name} before using this command.")),
            Err(why) => Err(why),
        },
    }
    .map(Reply::Text)
    .map_err(Reply::Text)
}

fn send_rcon(interaction: &Value, engine: &Engine, index: usize, expected: &str) -> Result<String, String> {
    let text = |name: &str| option(interaction, name).and_then(Value::as_str);
    let Some(command) = rcon_text(text("preset"), text("parameters"), text("raw")) else {
        return Err("Choose a preset, or type a command in raw.".into());
    };
    if !crate::web::single_command(&command) {
        return Err("Use a single command of up to 4096 bytes.".into());
    }
    let run = engine.active_run(index, expected)?;
    let reply = engine.rcon_kept(&run, &command);
    let clean = crate::ipc::Redactor::with_live_secrets(engine.config().secret_values(), &engine.live());
    match reply {
        // Secrets go first: escaped, a password with a mark in it would no longer be recognised.
        Ok(reply) => Ok(console_text(crate::rcon::Answer {
            text: clean.lines(&reply.text),
            ..reply
        })),
        Err(error) => Err(clean.text(&format!("Could not send that: {error}"), 4096)),
    }
}

/// A command's reply: Ok when it did what was asked or has it under way, Err when nothing was done.
type Answered = Result<Reply, Reply>;

/// Notes who asked for a change in Discord and whether it was done, never what they typed. `refused` is a fixed code.
fn note_change(interaction: &Value, engine: &Engine, name: &str, server: Option<(String, String)>, refused: Option<&str>) {
    let user = interaction["member"]["user"]["id"]
        .as_str()
        .filter(|id| valid_snowflake(id))
        .unwrap_or("without an id");
    crate::ipc::RemoteChange {
        who: format!("user {user}"),
        via: "Discord",
        action: if COMMANDS.contains(&name) { name } else { "an unknown command" }.into(),
        server,
    }
    .answered(engine, if refused.is_some() { 400 } else { 200 }, refused.unwrap_or(""));
}

/// Notes someone who was turned away, and the server they named if there is one.
fn note_turned_away(interaction: &Value, engine: &Engine, command: &str, why: &str) {
    let server = {
        let config = engine.config();
        find_server(&config, option(interaction, "server").and_then(Value::as_str))
            .ok()
            .and_then(|at| config.servers.get(at))
            .map(|s| (s.name.clone(), s.endpoint.clone()))
    };
    let code = if why == SESSION_OVER { "session_over" } else { "not_allowed" };
    note_change(interaction, engine, command, server, Some(code));
}

/// As `may_commit`, noting who was turned away.
fn admitted(interaction: &Value, command: &str, engine: &Engine, session: &Session) -> Result<(), String> {
    may_commit(interaction, command, engine, session).inspect_err(|why| note_turned_away(interaction, engine, command, why))
}

fn run_command(interaction: &Value, engine: &Arc<Engine>, session: &Session) -> Reply {
    let name = interaction["data"]["name"].as_str().unwrap_or("");
    let config = engine.config();
    if let Err(reason) = authorize(interaction, name, &config, session) {
        drop(config);
        note_turned_away(interaction, engine, name, &reason);
        return reason.into();
    }
    if name == "help" {
        return HELP.into();
    }
    if name == "status" || name == "list" {
        let live = engine.live();
        // Each line ends with the server's permanent id, which the server option also takes.
        // In the app's tab order; the id still names the server's own place.
        let lines: Vec<String> = config
            .tab_order()
            .into_iter()
            .filter_map(|i| Some((i, config.servers.get(i)?, live.get(i)?)))
            .enumerate()
            .map(|(n, (i, s, l))| {
                format!(
                    "{}. {} - {} - {} online (id {})",
                    n + 1,
                    label(s, &config),
                    l.state.label(),
                    l.players.len(),
                    s.local_name(i)
                )
            })
            .collect();
        return if lines.is_empty() {
            "No servers yet.".into()
        } else {
            clip(&lines.join("\n"), MAX_REPLY_CHARS).into()
        };
    }
    // The id is read in the same look, and every side effect checks it again as it is reserved, so
    // nothing reaches a server that moved into this place.
    let found = find_server(&config, option(interaction, "server").and_then(Value::as_str))
        .map(|index| (index, config.servers[index].endpoint.clone()));
    drop(config);
    let (index, endpoint) = match found {
        Ok(found) => found,
        Err(reason) => return reason.into(),
    };
    // The acknowledgement may have taken a while, and the bot may have been switched off meanwhile.
    if let Err(why) = admitted(interaction, name, engine, session) {
        return why.into();
    }
    act_on(interaction, engine, session, name, index, &endpoint)
}

/// Runs a command on the server found at `index`, which was `endpoint` when it was found, and notes the ones that
/// change something.
fn act_on(interaction: &Value, engine: &Arc<Engine>, session: &Session, name: &str, index: usize, endpoint: &str) -> Reply {
    // Read before, as an update or a list that moves can take the server's place meanwhile.
    let server = engine.server(index).filter(|s| s.endpoint == endpoint);
    let server = server.map(|s| (s.name, s.endpoint));
    let answered = perform(interaction, engine, session, name, index, endpoint);
    if !matches!(name, "get_game_ini" | "get_gus_ini" | "players") {
        // A command whose answer was lost may still have reached the console.
        let failed = if name == "rcon" { "not_confirmed" } else { "not_done" };
        note_change(interaction, engine, name, server, answered.is_err().then_some(failed));
    }
    answered.unwrap_or_else(|refused| refused)
}

/// Every side effect checks the server's id again as it is reserved.
fn perform(interaction: &Value, engine: &Arc<Engine>, session: &Session, name: &str, index: usize, endpoint: &str) -> Answered {
    let endpoint = endpoint.to_string();
    // A list that moved since gets the reason it moved, not one about whatever is in the place now.
    if !engine.names(index, &endpoint) {
        return Err(LIST_MOVED.into());
    }
    match name {
        "start" => match engine.start_outcome(index, Some(&endpoint)) {
            Ok(Outcome::Queued) => Ok("Start queued. Any required update runs first.".into()),
            Ok(_) => Ok("Starting.".into()),
            Err(why) => {
                let name = engine.server(index).map(|s| s.name).unwrap_or_default();
                crate::engine::write_app_log(&name, &format!("Discord asked to start it, but it didn't start: {why}"));
                Err(why.into())
            }
        },
        "get_game_ini" => Ok(read_ini(engine, index, &endpoint, "Game.ini")),
        "get_gus_ini" => Ok(read_ini(engine, index, &endpoint, "GameUserSettings.ini")),
        "set_game_ini" | "set_gus_ini" => {
            let file = if name == "set_game_ini" { "Game.ini" } else { "GameUserSettings.ini" };
            // Taken before the slow download, so the upload lands on this server whatever happens to the list.
            let Some(chosen) = engine.server(index).filter(|s| s.endpoint == endpoint) else { return Err(LIST_MOVED.into()) };
            // Checked again after the download, right before the files change.
            let commit = || may_commit(interaction, name, engine, session);
            replace_ini(interaction, engine, &chosen, file, commit).map(Reply::Text).map_err(Reply::Text)
        }
        "stop" => {
            if engine.stop_as(index, Some(&endpoint), 0, "", After::Nothing, |_| true) {
                Ok("Stopping now.".into())
            } else if engine.names(index, &endpoint) {
                // Discord has no command that cancels a countdown.
                Err(match engine.counting_down(index) {
                    true => "A countdown is already running for this server. Cancel the countdown in the app first, then try again.".into(),
                    false => engine.stop_refusal(index, After::Nothing).into(),
                })
            } else {
                Err(LIST_MOVED.into())
            }
        }
        "kill" => match engine.kill_as(index, &endpoint) {
            Ok(Killed::Ended) => Ok("Killed.".into()),
            Ok(Killed::NoProcess) => Err(NO_PROCESS.into()),
            Ok(Killed::Refused) => Err("Windows refused to stop the server, as it was started with administrator rights. Stop it from its console, or run the app as administrator.".into()),
            Err(why) => Err(why.into()),
        },
        "update" => match engine.state_of(index) {
            Some(State::Stopped) => update_reply(engine, index, &endpoint),
            Some(State::Running) => running_update_reply(engine, index, &endpoint),
            state @ Some(_) => Err(format!("{}.", crate::web::busy_for_update(state)).into()),
            None => Err(LIST_MOVED.into()),
        },
        "rcon" => send_rcon(interaction, engine, index, &endpoint).map(Reply::Text).map_err(Reply::Text),
        "players" | "saveworld" | "fullbackup" | "destroy" => running_server_command(engine, index, &endpoint, name),
        _ => Err("Unknown command.".into()),
    }
}

/// Builds the multipart body Discord needs for a reply with a file.
#[cfg(test)]
fn multipart(file: &str, bytes: &[u8]) -> Vec<u8> {
    multipart_body(
        &json!({ "type": 4, "data": { "flags": 64, "attachments": [{ "id": 0, "filename": file }] } }),
        file,
        bytes,
    )
    .1
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|window| window == needle)
}

fn multipart_body(payload: &Value, file: &str, bytes: &[u8]) -> (String, Vec<u8>) {
    let payload_text = payload.to_string();
    let mut boundary = BOUNDARY.to_string();
    while contains_bytes(bytes, boundary.as_bytes()) || payload_text.contains(&boundary) {
        boundary = format!("{BOUNDARY}-{}", crate::config::new_id());
    }
    let mut body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"payload_json\"\r\nContent-Type: application/json\r\n\r\n{payload_text}\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"files[0]\"; filename=\"{file}\"\r\nContent-Type: text/plain\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (boundary, body)
}

/// Runs `send`, and once more after the wait Discord asks for (at most `RETRY_AFTER_CAP`) if it
/// answers 429. The send must not turn statuses into errors, as that drops the wait; error
/// statuses still come back as errors from here.
fn with_retry(
    send: impl Fn() -> Result<ureq::http::Response<ureq::Body>, ureq::Error>,
) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
    let mut response = send()?;
    if response.status().as_u16() == 429 {
        let header = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let body = response.body_mut().with_config().limit(8192).read_json::<Value>().ok();
        thread::sleep(crate::webhooks::retry_wait(header.as_deref(), body.as_ref()).min(RETRY_AFTER_CAP));
        response = send()?;
    }
    match response.status().as_u16() {
        status if status >= 300 => Err(ureq::Error::StatusCode(status)),
        _ => Ok(response),
    }
}

fn valid_snowflake(id: &str) -> bool {
    !id.is_empty() && id.len() <= 32 && id.bytes().all(|b| b.is_ascii_digit())
}

fn valid_interaction_token(token: &str) -> bool {
    !token.is_empty()
        && !matches!(token, "." | "..")
        && token
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'/' | b'\\' | b'?' | b'#' | b'%'))
}

fn interaction_field<'a>(interaction: &'a Value, key: &str) -> Option<&'a str> {
    interaction[key].as_str().filter(|s| !s.is_empty())
}

fn callback_url(interaction: &Value) -> Option<String> {
    let id = interaction_field(interaction, "id").filter(|id| valid_snowflake(id))?;
    let token = interaction_field(interaction, "token").filter(|token| valid_interaction_token(token))?;
    Some(format!("{API}/interactions/{id}/{token}/callback"))
}

/// A deferred command needs both a callback and a valid destination for its final reply.
fn deferred_callback_url(interaction: &Value) -> Option<String> {
    interaction_field(interaction, "application_id").filter(|app| valid_snowflake(app))?;
    callback_url(interaction)
}

type Post = ureq::RequestBuilder<ureq::typestate::WithBody>;

/// A connection that is still being set up after this never reached Discord, which `run_after_defer` tells apart from a slow answer.
fn callback_limits(post: Post) -> Post {
    post.config()
        .timeout_global(Some(CALLBACK_LIMIT))
        .timeout_resolve(Some(CALLBACK_RESOLVE))
        .timeout_connect(Some(CALLBACK_CONNECT))
        .build()
}

fn post_callback(url: &str, body: &Value) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
    let response = callback_limits(crate::net::http().post(url)).send_json(body)?;
    if response.status().is_redirection() {
        return Err(ureq::Error::StatusCode(response.status().as_u16()));
    }
    Ok(response)
}

fn reply(interaction: &Value, answer: Reply) {
    let Some(url) = callback_url(interaction) else { return };
    let result = match answer {
        Reply::Later(text, rest) => {
            let body =
                json!({ "type": 4, "data": { "content": clip(&text, MAX_REPLY_CHARS), "flags": 64, "allowed_mentions": { "parse": [] } } });
            let sent = post_callback(&url, &body);
            finish_later(interaction, rest);
            sent
        }
        Reply::Text(text) => {
            let body =
                json!({ "type": 4, "data": { "content": clip(&text, MAX_REPLY_CHARS), "flags": 64, "allowed_mentions": { "parse": [] } } });
            post_callback(&url, &body)
        }
        Reply::File(name, bytes) => {
            let (boundary, body) = multipart_body(
                &json!({ "type": 4, "data": { "flags": 64, "attachments": [{ "id": 0, "filename": name }] } }),
                name,
                &bytes,
            );
            callback_limits(crate::net::http().post(&url))
                .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
                .send(&body[..])
        }
    };
    if let Err(error) = result {
        // The address holds the interaction's token, so only the kind of failure is kept.
        let reason = crate::net::plain_error(&error);
        say_rarely(&format!("A reply to a Discord command failed: {reason}"));
    }
}

/// Tells Discord the answer is coming, which buys more than its usual three seconds.
fn defer(url: &str) -> Result<(), ureq::Error> {
    let body = json!({ "type": 5, "data": { "flags": 64 } });
    post_callback(url, &body).map(drop)
}

/// Whether a call failed before anything was sent: the lookup or the connection (TLS included) timed out, failed or
/// was refused. ureq passes a failed lookup on as Windows' own error (its resolver.rs), 11001 to 11004
/// (https://learn.microsoft.com/windows/win32/winsock/windows-sockets-error-codes-2).
fn never_reached(error: &ureq::Error) -> bool {
    use std::io::ErrorKind::{AddrNotAvailable, ConnectionRefused, HostUnreachable, NetworkUnreachable};
    match error {
        ureq::Error::Timeout(ureq::Timeout::Resolve | ureq::Timeout::Connect)
        | ureq::Error::HostNotFound
        | ureq::Error::RequireHttpsOnly(_)
        | ureq::Error::ConnectionFailed => true,
        ureq::Error::Io(error) => {
            matches!(
                error.kind(),
                AddrNotAvailable | ConnectionRefused | HostUnreachable | NetworkUnreachable
            ) || cfg!(windows) && error.raw_os_error().is_some_and(|code| (11001..=11004).contains(&code))
        }
        _ => false,
    }
}

/// Runs `run` unless Discord definitively refused the acknowledgement (an expired or already answered
/// interaction, a bad token, or a rate-limited callback: any 4xx), or it never got as far as Discord
/// (`never_reached`), when Discord shows "did not respond" and the person will give the command again.
/// A later timeout or 5xx proves nothing, so the command still runs.
fn run_after_defer<T>(deferred: Result<(), ureq::Error>, run: impl FnOnce() -> T) -> Option<T> {
    if let Err(error) = &deferred {
        let reason = crate::net::plain_error(error);
        let refused = matches!(error, ureq::Error::StatusCode(status) if (300..500).contains(status));
        if refused || never_reached(error) {
            say_rarely(&format!(
                "A Discord command was not run because Discord didn't take its acknowledgement: {reason}"
            ));
            return None;
        }
        say_rarely(&format!(
            "A Discord command's acknowledgement failed, so it was run anyway: {reason}"
        ));
    }
    Some(run())
}

/// The address holds the interaction's token, so only the kind of failure is kept.
fn note_followup(result: Result<ureq::http::Response<ureq::Body>, ureq::Error>) {
    if let Err(error) = result {
        let reason = crate::net::plain_error(&error);
        say_rarely(&format!("A Discord command ran, but its reply could not be delivered: {reason}"));
    }
}

/// Where a deferred reply is filled in.
fn original_url(interaction: &Value) -> Option<String> {
    let app = interaction_field(interaction, "application_id").filter(|app| valid_snowflake(app))?;
    let token = interaction_field(interaction, "token").filter(|token| valid_interaction_token(token))?;
    Some(format!("{API}/webhooks/{app}/{token}/messages/@original"))
}

fn finish_deferred(interaction: &Value, text: &str) {
    let Some(url) = original_url(interaction) else { return };
    let body = json!({ "content": clip(text, MAX_REPLY_CHARS), "allowed_mentions": { "parse": [] } });
    note_followup(with_retry(|| {
        crate::net::http()
            .patch(&url)
            .config()
            .http_status_as_error(false)
            .build()
            .send_json(&body)
    }));
}

/// Fills in a deferred reply with a file, which is how a slow download is answered.
fn finish_deferred_file(interaction: &Value, file: &str, bytes: &[u8]) {
    let Some(url) = original_url(interaction) else { return };
    let (boundary, body) = multipart_body(&json!({ "attachments": [{ "id": 0, "filename": file }] }), file, bytes);
    note_followup(with_retry(|| {
        crate::net::http()
            .patch(&url)
            .config()
            .http_status_as_error(false)
            .build()
            .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
            .send(&body[..])
    }));
}

fn handle_interaction(interaction: &Value, engine: &Arc<Engine>, session: &Session) {
    if interaction["type"] == AUTOCOMPLETE {
        autocomplete(interaction, engine, session);
        return;
    }
    let name = interaction["data"]["name"].as_str().unwrap_or("");
    // Discord only waits 3 seconds, and only these always answer in time. A settings download
    // reads a file and uploads it, so it is answered later like the rest.
    let quick = matches!(name, "status" | "list" | "help");
    if quick {
        reply(interaction, run_command(interaction, engine, session));
        return;
    }
    if let Err(reason) = admitted(interaction, name, engine, session) {
        reply(interaction, reason.into());
        return;
    }
    let Some(url) = deferred_callback_url(interaction) else {
        return;
    };
    let answer = run_after_defer(defer(&url), || run_command(interaction, engine, session));
    match answer {
        Some(Reply::Text(text)) => finish_deferred(interaction, &text),
        Some(Reply::File(file, bytes)) => finish_deferred_file(interaction, file, &bytes),
        Some(Reply::Later(text, rest)) => {
            finish_deferred(interaction, &text);
            finish_later(interaction, rest);
        }
        None => {}
    }
}

/// Changes the reply to what `rest` returns, on a thread of its own, after the first answer is sent.
fn finish_later(interaction: &Value, rest: UpdateFollowup) {
    let interaction = interaction.clone();
    if let Err(error) = thread::Builder::new().spawn(move || rest.deliver(|text| finish_deferred(&interaction, text))) {
        say_rarely(&format!("The bot could not start the update follow-up: {error}"));
    }
}

/// Discord closed the connection with this code.
#[derive(Debug)]
struct Closed(u16);

impl std::fmt::Display for Closed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match fatal_reason(self.0) {
            Some(reason) => write!(f, "{reason} (code {})", self.0),
            None => write!(f, "Discord closed the connection (code {})", self.0),
        }
    }
}

impl std::error::Error for Closed {}

/// Why retrying is pointless after this close code, or `None` when a new connection may work.
fn fatal_reason(code: u16) -> Option<&'static str> {
    match code {
        4004 => Some("Discord rejected the bot token"),
        4010 => Some("Discord rejected the shard setup"),
        4011 => Some("Discord says the bot needs sharding"),
        4012 => Some("Discord does not support this gateway version"),
        4013 => Some("Discord rejected the intents"),
        4014 => Some("The bot is missing an intent it needs enabled in the Discord developer portal"),
        _ => None,
    }
}

/// How long to wait before the next connection attempt: 5 seconds, doubling up to 5 minutes.
fn retry_delay(failures: u32) -> Duration {
    RETRY_FIRST
        .saturating_mul(1u32 << failures.saturating_sub(1).min(16))
        .min(RETRY_MAX)
}

/// What the read loop does with a gateway message.
#[derive(Debug, PartialEq)]
enum Step {
    Carry,
    Reconnect,
    Fail,
}

/// Reconnect (7) is routine, so it retries at once. Invalid Session (9) is counted as a failure,
/// so one that keeps coming back backs off instead of reconnecting every few seconds forever.
fn gateway_step(op: &Value) -> Step {
    match op.as_u64() {
        Some(7) => Step::Reconnect,
        Some(9) => Step::Fail,
        _ => Step::Carry,
    }
}

/// Discord can deliver an interaction more than once. A callback timeout may still have allowed
/// its command to run, so avoid starting it again even after reconnecting.
#[derive(Default)]
struct SeenInteractions {
    ids: HashSet<u64>,
    oldest_first: VecDeque<u64>,
}

impl SeenInteractions {
    fn admit(&mut self, interaction: &Value) -> bool {
        let Some(id) = interaction_field(interaction, "id").and_then(|id| id.parse::<u64>().ok()) else {
            return false;
        };
        if !self.ids.insert(id) {
            return false;
        }
        self.oldest_first.push_back(id);
        if self.oldest_first.len() > RECENT_INTERACTIONS {
            if let Some(expired) = self.oldest_first.pop_front() {
                self.ids.remove(&expired);
            }
        }
        true
    }
}

/// Moves the session count on when a session ends, however it ends, so its commands do nothing after.
/// Not when the next connection will carry on this same session (`Resume`), as its commands are still wanted.
struct SessionEnds<'a>(bool, &'a AtomicU64);

impl Drop for SessionEnds<'_> {
    fn drop(&mut self) {
        if !self.0 {
            self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

/// What the next connection needs to carry on the gateway session Discord still holds, so events sent while
/// reconnecting aren't lost (https://docs.discord.com/developers/events/gateway#resuming).
struct Resume {
    token: String,
    id: String,
    url: String,
    sequence: Value,
    /// The count of the session that received the commands still running.
    number: u64,
}

/// The session as the connection in progress knows it.
#[derive(Default)]
struct Carry {
    /// Session id and `resume_gateway_url`, once Discord has given them.
    link: Option<(String, String)>,
    sequence: Value,
    /// Discord said this session can't be resumed.
    invalid: bool,
    /// Discord has answered with READY or RESUMED, so this connection took.
    confirmed: bool,
}

/// Where a resumed connection goes: Discord's `resume_gateway_url`, only if it is one of Discord's own hosts.
fn resume_target(url: &str) -> Option<(String, String)> {
    let host = url.strip_prefix("wss://")?.trim_end_matches('/');
    let prefix = host.strip_suffix(".discord.gg")?;
    let valid_labels = !prefix.is_empty()
        && prefix.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        });
    valid_labels.then(|| (host.to_string(), format!("wss://{host}/?v=10&encoding=json")))
}

/// Whether Discord allows a session that ended like this to be resumed: not after a close it has said ends it
/// (a bad token or intents, an invalid sequence, a timed out session).
fn may_resume(result: &Result<(), Box<dyn std::error::Error>>, invalid: bool) -> bool {
    match result {
        _ if invalid => false,
        Ok(()) => true,
        Err(error) => error
            .downcast_ref::<Closed>()
            .is_none_or(|closed| fatal_reason(closed.0).is_none() && !matches!(closed.0, 4007 | 4009)),
    }
}

/// One connection to the gateway. A session Discord still holds is resumed on the next one, unless it can't be.
/// `count` is `SESSION` and `dial` reaches Discord, outside tests.
fn session(
    token: &str,
    engine: &Arc<Engine>,
    seen: &mut SeenInteractions,
    resume: &mut Option<Resume>,
    count: &AtomicU64,
    dial: Dial,
) -> Result<(), Box<dyn std::error::Error>> {
    let attempt = resume.take().filter(|earlier| earlier.token == token);
    let number = attempt.as_ref().map_or_else(
        || count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1,
        |earlier| earlier.number,
    );
    let mut ends = SessionEnds(false, count);
    let resuming = attempt.is_some();
    let mut carry = attempt
        .map(|earlier| Carry {
            link: Some((earlier.id, earlier.url)),
            sequence: earlier.sequence,
            ..Carry::default()
        })
        .unwrap_or_default();
    let result = connection(
        token,
        engine,
        seen,
        &Session {
            number,
            token: token.to_string(),
        },
        &mut carry,
        dial,
    );
    let wanted = {
        let config = engine.config();
        config.discord_token == token && config.bot_enabled
    };
    // A resume that never took is not tried again, so one that can't work falls back to a new session.
    if wanted && (carry.confirmed || !resuming) && may_resume(&result, carry.invalid) {
        if let Some((id, url)) = carry.link.take() {
            *resume = Some(Resume {
                token: token.to_string(),
                id,
                url,
                sequence: carry.sequence,
                number,
            });
            ends.0 = true;
        }
    }
    result
}

type Socket = tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>;
type Dial<'a> = &'a dyn Fn(&str, &str) -> Result<Socket, Box<dyn std::error::Error>>;

/// Connects to this gateway host, with its address.
fn dial_discord(host: &str, gateway: &str) -> Result<Socket, Box<dyn std::error::Error>> {
    // Discord has IPv6 and IPv4 addresses, and the first may be one this PC can't reach.
    let mut found: Result<TcpStream, String> = Err("Could not find Discord".into());
    for address in (host, 443).to_socket_addrs()? {
        found = TcpStream::connect_timeout(&address, CONNECT_LIMIT).map_err(|e| e.to_string());
        if found.is_ok() {
            break;
        }
    }
    let stream = found?;
    stream.set_read_timeout(Some(CONNECT_LIMIT))?;
    stream.set_write_timeout(Some(CONNECT_LIMIT))?;
    let (socket, _) = client_tls(gateway, stream).map_err(|e| e.to_string())?;
    Ok(socket)
}

fn connection(
    token: &str,
    engine: &Arc<Engine>,
    seen: &mut SeenInteractions,
    current: &Session,
    carry: &mut Carry,
    dial: Dial,
) -> Result<(), Box<dyn std::error::Error>> {
    let target = carry.link.as_ref().and_then(|(_, url)| resume_target(url));
    if target.is_none() {
        *carry = Carry::default();
    }
    let (host, gateway) = target.unwrap_or_else(|| (GATEWAY_HOST.to_string(), GATEWAY.to_string()));
    let mut socket = dial(&host, &gateway)?;
    let hello: Value = serde_json::from_str(socket.read()?.to_text()?)?;
    let beat = Duration::from_millis(hello["d"]["heartbeat_interval"].as_u64().unwrap_or(41_250).clamp(1_000, 300_000));
    // Carrying on a session needs no new identity; Discord replays what was missed.
    let first = match &carry.link {
        Some((id, _)) => json!({ "op": 6, "d": { "token": token, "session_id": id, "seq": carry.sequence } }),
        None => json!({ "op": 2, "d": { "token": token, "intents": 0,
            "properties": { "os": std::env::consts::OS, "browser": "ark-server-hub", "device": "ark-server-hub" } } }),
    };
    socket.send(Message::text(first.to_string()))?;
    // Windows connects through native-tls and Linux through rustls (see Cargo.toml).
    #[cfg(windows)]
    let tls = match socket.get_mut() {
        tungstenite::stream::MaybeTlsStream::NativeTls(tls) => Some(tls.get_mut()),
        _ => None,
    };
    #[cfg(not(windows))]
    let tls = match socket.get_mut() {
        tungstenite::stream::MaybeTlsStream::Rustls(tls) => Some(tls.get_mut()),
        _ => None,
    };
    if let Some(tcp) = tls {
        tcp.set_read_timeout(Some(Duration::from_secs(5)))?;
    }
    let mut last_beat = Instant::now();
    // Discord answers every heartbeat; a missing answer means the connection is dead.
    let mut acked = true;
    let mut last_status: Option<Instant> = None;
    let board = shared_board();
    let mut sequence = carry.sequence.clone();
    *lock(&engine.bot_status) = "Connected".to_string();
    loop {
        if engine.config().discord_token != token {
            return Ok(());
        }
        if !engine.config().bot_enabled {
            delete_board(token, &mut lock(board));
            return Ok(());
        }
        if last_status.is_none_or(|t| t.elapsed() >= STATUS_EVERY) {
            last_status = Some(Instant::now());
            // On its own thread, as a slow reply here would hold up heartbeats and commands.
            let (engine, token) = (engine.clone(), token.to_string());
            let _ = thread::Builder::new().spawn(move || {
                if let Ok(mut board) = board.try_lock() {
                    update_status(crate::net::http(), API, &token, &engine, &mut board);
                }
            });
        }
        if last_beat.elapsed() >= beat {
            if !acked {
                return Err("Discord stopped answering heartbeats".into());
            }
            acked = false;
            socket.send(Message::text(json!({ "op": 1, "d": sequence }).to_string()))?;
            last_beat = Instant::now();
        }
        let message = match socket.read() {
            Ok(message) => message,
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
            Err(error) => return Err(error.into()),
        };
        if let Message::Close(frame) = &message {
            return Err(Closed(frame.as_ref().map_or(1005, |f| u16::from(f.code))).into());
        }
        let Ok(text) = message.to_text() else { continue };
        let Ok(event) = serde_json::from_str::<Value>(text) else { continue };
        if !event["s"].is_null() {
            sequence = event["s"].clone();
            carry.sequence = sequence.clone();
        }
        if event["op"] == 11 {
            acked = true;
        }
        // Discord can ask for a heartbeat at once, and answers it like any other.
        if event["op"] == 1 {
            socket.send(Message::text(json!({ "op": 1, "d": sequence }).to_string()))?;
            last_beat = Instant::now();
        }
        match gateway_step(&event["op"]) {
            Step::Carry => {}
            Step::Reconnect => return Ok(()),
            Step::Fail => {
                carry.invalid = true;
                return Err("Discord said the session isn't valid".into());
            }
        }
        carry.confirmed |= matches!(event["t"].as_str(), Some("READY" | "RESUMED"));
        match event["t"].as_str() {
            Some("READY") => {
                if let (Some(id), Some(url)) = (event["d"]["session_id"].as_str(), event["d"]["resume_gateway_url"].as_str()) {
                    carry.link = Some((id.to_string(), url.to_string()));
                }
                if let Some(app) = event["d"]["application"]["id"].as_str().filter(|app| valid_snowflake(app)) {
                    app.clone_into(&mut lock(&engine.bot_app_id));
                    let url = format!("{API}/applications/{app}/commands");
                    let body = commands(!engine.config().bot_permissions.is_empty());
                    // On its own thread, as a slow Discord API mustn't hold up the heartbeat.
                    let (engine, token) = (engine.clone(), token.to_string());
                    let _ = thread::Builder::new().spawn(move || {
                        // A refused list of commands is worth a note but not a new connection.
                        if let Err(error) = crate::net::http()
                            .put(&url)
                            .header("Authorization", &format!("Bot {token}"))
                            .send_json(body)
                        {
                            let reason = crate::net::plain_error(&error);
                            say_rarely(&format!("Discord refused the slash commands: {reason}"));
                            engine.toast(format!("Discord refused the slash commands: {reason}"));
                        }
                    });
                }
            }
            Some("INTERACTION_CREATE") => {
                if event["d"]["type"] != AUTOCOMPLETE && !seen.admit(&event["d"]) {
                    continue;
                }
                // On its own thread, because a slow command mustn't stop the heartbeat.
                let (interaction, engine, received) = (event["d"].clone(), engine.clone(), current.clone());
                if let Some(flight) = enter(&HANDLERS, MAX_HANDLERS) {
                    let _ = thread::Builder::new().spawn(move || {
                        let _flight = flight;
                        handle_interaction(&interaction, &engine, &received);
                    });
                } else if interaction["type"] != AUTOCOMPLETE {
                    // The answer is sent on a thread too, a few at most, so a flood can't stall the heartbeat.
                    if let Some(flight) = enter(&BUSY_REPLIES, MAX_HANDLERS) {
                        let _ = thread::Builder::new().spawn(move || {
                            let _flight = flight;
                            reply(&interaction, "The bot is busy right now, try again in a moment.".into());
                        });
                    }
                }
            }
            _ => {}
        }
    }
}

/// Channels and roles to choose from, as ID and label.
#[derive(Clone, Default)]
pub struct DiscordLists {
    pub channels: Vec<(String, String)>,
    pub roles: Vec<(String, String)>,
    /// `None` when Discord wouldn't list them, which is its default for bots.
    pub members: Option<Vec<(String, String)>>,
}

/// Text channels grouped by category in Discord's own order, with uncategorised ones last.
fn channel_choices(channels: &[Value]) -> Vec<(String, String)> {
    let number = |channel: &Value, key: &str| channel[key].as_i64().unwrap_or(0);
    let category = |id: &str| channels.iter().find(|c| c["id"] == id && number(c, "type") == CATEGORY_CHANNEL);
    let mut rows: Vec<(i64, i64, String, String)> = channels
        .iter()
        .filter(|channel| TEXT_CHANNELS.contains(&number(channel, "type")))
        .filter_map(|channel| {
            let (id, name) = (channel["id"].as_str()?, channel["name"].as_str()?);
            let parent = channel["parent_id"].as_str().and_then(category);
            let order = parent.map_or(i64::MAX, |p| number(p, "position"));
            let label = parent
                .and_then(|p| p["name"].as_str())
                .map_or_else(|| format!("#{name}"), |group| format!("{group} / #{name}"));
            Some((order, number(channel, "position"), id.to_string(), label))
        })
        .collect();
    rows.sort();
    rows.into_iter().map(|(_, _, id, label)| (id, label)).collect()
}

/// Every role except the one everybody has, which shares the Discord server's ID.
fn role_choices(roles: &[Value], guild: &str) -> Vec<(String, String)> {
    let named = roles
        .iter()
        .filter(|role| role["id"] != guild)
        .filter_map(|role| Some((role["id"].as_str()?.to_string(), role["name"].as_str()?.to_string())));
    let mut rows: Vec<(String, String)> = named.collect();
    rows.sort_by_key(|(_, name)| name.to_lowercase());
    rows
}

/// People only, by the name they show in that Discord server, with their account name after it.
fn member_choices(members: &[Value]) -> Vec<(String, String)> {
    let person = |member: &Value| {
        let user = &member["user"];
        let account = user["username"].as_str()?;
        let shown = member["nick"]
            .as_str()
            .or(user["global_name"].as_str())
            .filter(|name| *name != account);
        Some((
            user["id"].as_str()?.to_string(),
            shown.map_or_else(|| account.to_string(), |name| format!("{name} ({account})")),
        ))
    };
    let mut rows: Vec<(String, String)> = members
        .iter()
        .filter(|member| member["user"]["bot"] != true)
        .filter_map(person)
        .collect();
    rows.sort_by_key(|(_, name)| name.to_lowercase());
    rows
}

/// shortcut: stops at 5000 members, past which IDs can still be pasted; raise the page count if
/// that proves too few.
fn load_members(token: &str, guild: &str) -> Option<Vec<(String, String)>> {
    let mut all: Vec<Value> = Vec::new();
    let mut after = "0".to_string();
    for _ in 0..MEMBER_PAGES {
        let Ok(page) = fetch_list(token, &format!("{API}/guilds/{guild}/members?limit={MEMBER_PAGE}&after={after}")) else {
            return (!all.is_empty()).then(|| member_choices(&all));
        };
        let last = page
            .last()
            .and_then(|member| member["user"]["id"].as_str())
            .filter(|id| valid_snowflake(id))
            .map(str::to_string)
            .filter(|_| page.len() == MEMBER_PAGE);
        all.extend(page);
        match last {
            Some(id) => after = id,
            None => break,
        }
    }
    Some(member_choices(&all))
}

/// This goes into a web address, so nothing but digits gets through.
pub fn valid_guild(guild: &str) -> bool {
    !guild.is_empty() && guild.chars().all(|c| c.is_ascii_digit())
}

fn fetch_list(token: &str, url: &str) -> Result<Vec<Value>, String> {
    let mut reply = crate::net::http()
        .get(url)
        .header("Authorization", &format!("Bot {token}"))
        .call()
        .map_err(|e| crate::net::plain_error(&e))?;
    reply.body_mut().read_json().map_err(|e| crate::net::plain_error(&e))
}

/// Asks Discord for its channels, roles and members. Waits on the network, so call it off the window's thread.
pub fn load_lists(token: &str, guild: &str) -> Result<DiscordLists, String> {
    if !valid_guild(guild) {
        return Err("A Discord server ID is all digits".into());
    }
    let channels = fetch_list(token, &format!("{API}/guilds/{guild}/channels"))?;
    let roles = fetch_list(token, &format!("{API}/guilds/{guild}/roles"))?;
    Ok(DiscordLists {
        channels: channel_choices(&channels),
        roles: role_choices(&roles, guild),
        members: load_members(token, guild),
    })
}

/// The link that adds this bot to a Discord server.
pub fn invite_link(app_id: &str) -> String {
    format!("https://discord.com/oauth2/authorize?client_id={app_id}&permissions={INVITE_PERMISSIONS}&scope=bot+applications.commands")
}

/// Sends the slash commands to Discord again, for when they've gone out of date.
pub fn update_commands(engine: &Arc<Engine>) {
    let body = commands(!engine.config().bot_permissions.is_empty());
    send_commands(engine, body, "Slash commands updated");
}

/// Removes the bot's slash commands from Discord.
pub fn remove_commands(engine: &Arc<Engine>) {
    send_commands(engine, json!([]), "Slash commands removed");
}

fn send_commands(engine: &Arc<Engine>, body: Value, done: &'static str) {
    let token = engine.config().discord_token.clone();
    let app = lock(&engine.bot_app_id).clone();
    if !valid_snowflake(&app) {
        engine.toast("Connect the bot first");
        return;
    }
    let engine = engine.clone();
    let _ = thread::Builder::new().spawn(move || {
        let url = format!("{API}/applications/{app}/commands");
        let result = crate::net::http()
            .put(&url)
            .header("Authorization", &format!("Bot {token}"))
            .send_json(body);
        engine.toast(result.map_or_else(
            |e| format!("Discord refused that: {}", crate::net::plain_error(&e)),
            |_| done.to_string(),
        ));
    });
}

/// Sleeps up to `wait`, but wakes when the token changes or the bot is switched off, so a fix in settings isn't held back.
fn nap(engine: &Engine, token: &str, wait: Duration) {
    let end = Instant::now() + wait;
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        thread::sleep(left.min(Duration::from_secs(1)));
        let config = engine.config();
        if config.discord_token != token || !config.bot_enabled {
            return;
        }
    }
}

/// The token to connect with, or None while the bot is off. That ends a session kept for resuming, so its
/// commands do nothing once the bot is on again.
fn token_in_use(engine: &Engine, resume: &mut Option<Resume>, count: &AtomicU64) -> Option<String> {
    let token = {
        let config = engine.config();
        (config.bot_enabled && !config.discord_token.is_empty()).then(|| config.discord_token.clone())
    };
    if token.is_none() && resume.take().is_some() {
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    token
}

/// Keeps the bot connected, following the token in settings and backing off between failed attempts.
pub fn run(engine: Arc<Engine>) {
    thread::spawn(move || {
        let mut failures: u32 = 0;
        let mut seen = SeenInteractions::default();
        let mut resume: Option<Resume> = None;
        loop {
            let Some(token) = token_in_use(&engine, &mut resume, &SESSION) else {
                *lock(&engine.bot_status) = "Not connected".to_string();
                thread::sleep(Duration::from_secs(2));
                continue;
            };
            *lock(&engine.bot_status) = "Connecting...".to_string();
            let started = Instant::now();
            let result = session(&token, &engine, &mut seen, &mut resume, &SESSION, &dial_discord);
            if started.elapsed() >= STABLE_AFTER {
                failures = 0;
            }
            match result {
                // A routine reconnect asked for by Discord carries on at once, so what it sends meanwhile isn't lost.
                Ok(()) if resume.is_some() => nap(&engine, &token, Duration::from_secs(1)),
                Ok(()) => nap(&engine, &token, RETRY_FIRST),
                Err(error) => {
                    let fatal = error.downcast_ref::<Closed>().is_some_and(|c| fatal_reason(c.0).is_some());
                    if fatal {
                        *lock(&engine.bot_status) = format!("Disconnected: {error}");
                        say_rarely(&format!("The bot stopped for good: {error}"));
                        engine.toast(format!("The bot stopped: {error}. Fix it in settings and it will try again."));
                        // Wait for a different token or for the bot to be switched off and on.
                        // Two engine.config() calls in one condition would hold the first guard while taking the second.
                        loop {
                            let unchanged = {
                                let config = engine.config();
                                config.discord_token == token && config.bot_enabled
                            };
                            if !unchanged {
                                break;
                            }
                            thread::sleep(Duration::from_secs(2));
                        }
                        failures = 0;
                        continue;
                    }
                    failures = failures.saturating_add(1);
                    let wait = retry_delay(failures);
                    *lock(&engine.bot_status) = format!("Disconnected: {error}. Retrying in {} s", wait.as_secs());
                    // The same failure on every retry is noted once every 10 minutes.
                    say_rarely(&format!("The bot couldn't stay connected to Discord: {error}"));
                    nap(&engine, &token, wait);
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(name: &str, session: &str, folder: &str) -> Server {
        Server {
            name: name.into(),
            session_name: session.into(),
            folder: folder.into(),
            ..Server::default()
        }
    }

    fn engine_with(server: Server) -> Arc<Engine> {
        Engine::new(
            crate::config::Config {
                servers: vec![server],
                no_save: true,
                ..Default::default()
            },
            false,
        )
    }

    fn upload_engine(server: Server, root: &std::path::Path) -> Arc<Engine> {
        let engine = engine_with(server);
        engine.use_test_settings_target(&root.join("app").join("config.json"));
        engine.config().no_save = false;
        engine
    }

    /// A bot set up for Discord server 1, with an administrator's command from there.
    fn bot_engine(servers: Vec<Server>) -> Arc<Engine> {
        Engine::new(
            Config {
                servers,
                no_save: true,
                bot_enabled: true,
                discord_token: "token".into(),
                bot_guild: "1".into(),
                ..Config::default()
            },
            false,
        )
    }

    fn command(name: &str, member: Value) -> Value {
        json!({ "guild_id": "1", "member": member, "data": { "name": name } })
    }

    fn admin() -> Value {
        json!({ "permissions": "8", "roles": [], "user": { "id": "7" } })
    }

    fn this_session() -> Session {
        Session {
            number: SESSION.load(std::sync::atomic::Ordering::SeqCst),
            token: "token".into(),
        }
    }

    #[test]
    fn a_command_does_nothing_once_its_session_is_over() {
        let engine = bot_engine(vec![Server {
            endpoint: "a".into(),
            ..Server::default()
        }]);
        let granted = json!({ "permissions": "0", "roles": [], "user": { "id": "5" } });
        engine.config().bot_permissions.insert(
            "kill".into(),
            crate::config::BotPermission {
                roles: vec![],
                users: vec!["5".into()],
            },
        );
        let kill = command("kill", granted);
        assert_eq!(may_commit(&kill, "kill", &engine, &this_session()), Ok(()));
        let ended = Session {
            number: this_session().number.wrapping_add(1000),
            ..this_session()
        };
        assert_eq!(
            may_commit(&kill, "kill", &engine, &ended).unwrap_err(),
            SESSION_OVER,
            "the session that received it has ended"
        );
        engine.config().discord_token = "replaced".into();
        assert_eq!(
            may_commit(&kill, "kill", &engine, &this_session()).unwrap_err(),
            SESSION_OVER,
            "the bot was given another token"
        );
        engine.config().discord_token = "token".into();
        engine.config().bot_enabled = false;
        assert_eq!(
            may_commit(&kill, "kill", &engine, &this_session()).unwrap_err(),
            SESSION_OVER,
            "the bot was switched off"
        );
        engine.config().bot_enabled = true;
        engine.config().bot_permissions.clear();
        assert!(
            may_commit(&kill, "kill", &engine, &this_session()).is_err(),
            "the grant was taken away"
        );
        engine.live()[0].state = State::Running;
        let reply = |session: &Session| match run_command(&command("kill", admin()), &engine, session) {
            Reply::Text(text) => text,
            _ => String::new(),
        };
        assert_eq!(reply(&ended), SESSION_OVER);
        for name in ["status", "list"] {
            assert!(matches!(run_command(&command(name, admin()), &engine, &ended), Reply::Text(text) if text == SESSION_OVER));
        }
        assert!(
            !engine.live()[0].cancel.load(std::sync::atomic::Ordering::Relaxed),
            "nothing was killed"
        );
    }

    #[test]
    fn autocomplete_only_shares_choices_with_the_current_session_and_command() {
        let engine = bot_engine(vec![named("Island", "a", "C:/a")]);
        let mut config = engine.config();
        config.rcon_commands = vec!["SaveWorld".into()];
        let current = this_session();
        let ended = Session {
            number: current.number.wrapping_add(1),
            ..current.clone()
        };
        let request = |name: &str, field: &str| {
            let mut interaction = command(name, admin());
            interaction["data"]["options"] = json!([{ "focused": true, "name": field, "value": "" }]);
            interaction
        };
        let preset = request("rcon", "preset");
        let server = request("start", "server");
        assert_eq!(autocomplete_choices(&preset, &config, &current)[0]["value"], "SaveWorld");
        assert_eq!(autocomplete_choices(&server, &config, &current).len(), 1);
        assert!(autocomplete_choices(&request("start", "preset"), &config, &current).is_empty());
        assert!(autocomplete_choices(&preset, &config, &ended).is_empty());
        assert!(autocomplete_choices(&server, &config, &ended).is_empty());
        config.bot_enabled = false;
        assert!(autocomplete_choices(&preset, &config, &current).is_empty());
        config.bot_enabled = true;
        config.discord_token.clear();
        assert!(autocomplete_choices(&server, &config, &current).is_empty());
    }

    #[test]
    fn deferred_commands_need_a_valid_reply_destination() {
        let mut event = json!({ "id": "123", "token": "test" });
        assert!(deferred_callback_url(&event).is_none());
        event["application_id"] = json!("invalid");
        assert!(deferred_callback_url(&event).is_none());
        event["application_id"] = json!("456");
        assert!(deferred_callback_url(&event).is_some());
    }

    #[test]
    fn discord_says_what_a_command_really_did() {
        let engine = bot_engine(vec![Server {
            endpoint: "a".into(),
            ..Server::default()
        }]);
        let reply = |name: &str| match run_command(&command(name, admin()), &engine, &this_session()) {
            Reply::Text(text) => text,
            _ => String::new(),
        };
        assert_ne!(reply("kill"), "Killed.", "a stopped server can't be killed");
        assert_ne!(reply("stop"), "Stopping now.", "nor stopped");
        let update = reply("update");
        assert!(update.contains("install folder"), "no folder, so no update: {update}");
        engine.live()[0].state = State::Starting;
        assert_eq!(reply("kill"), NO_PROCESS, "no process yet, so nothing was killed");
    }

    #[cfg(windows)]
    #[test]
    fn a_discord_world_save_says_whether_the_world_reached_the_disk() {
        use std::io::Write;
        let root = std::env::temp_dir().join(format!("hub-pri303-{}", crate::config::new_id()));
        for saves in [true, false] {
            let console = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let server = Server {
                name: "Island".into(),
                endpoint: "id-a".into(),
                folder: root.display().to_string(),
                map: "TheIsland_WP".into(),
                rcon_enabled: true,
                rcon_port: console.local_addr().unwrap().port(),
                rcon_password: "pw".into(),
                ..Server::default()
            };
            std::fs::create_dir_all(server.saves_dir()).unwrap();
            let world = server.saves_dir().join("TheIsland_WP.ark");
            std::fs::write(&world, "old").unwrap();
            let writes = world.clone();
            std::thread::spawn(move || {
                let Ok((mut stream, _)) = console.accept() else { return };
                for kind in [2, 0] {
                    let (id, _, _) = crate::rcon::read_packet(&mut stream).unwrap();
                    if kind == 0 && saves {
                        std::thread::sleep(Duration::from_millis(50));
                        std::fs::write(&writes, "saved").unwrap();
                    }
                    stream.write_all(&crate::rcon::packet(id, kind, "ok")).unwrap();
                }
            });
            let engine = bot_engine(vec![server.clone()]);
            {
                let mut live = engine.live();
                live[0].state = State::Running;
                live[0].process = crate::process::Process::open_or_watch(std::process::id());
                live[0].run_binds = Some(crate::launch::effective(&server));
                live[0].run_password = Some("pw".into());
                live[0].run_world = Some(world);
            }
            let Ok(Reply::Later(first, followup)) = running_server_command(&engine, 0, "id-a", "saveworld") else {
                panic!("it must be followed up")
            };
            assert!(first.contains("This message will say"), "{first}");
            let mut told = String::new();
            followup.deliver(|text| told = text.to_string());
            assert_eq!(told.contains("confirmed on disk") && !told.contains("NOT"), saves, "{told}");
            engine.live()[0].process = None;
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn discord_picks_servers_by_their_permanent_id() {
        let mut config = Config {
            servers: vec![
                Server {
                    endpoint: "id-a".into(),
                    ..named("Island", "", "C:/one")
                },
                Server {
                    endpoint: "id-b".into(),
                    ..named("Ragnarok", "", "C:/two")
                },
            ],
            ..Config::default()
        };
        let choices = server_choices(&config, "");
        assert_eq!(
            (&choices[1]["name"], &choices[1]["value"]),
            (&json!("Ragnarok"), &json!("id-b")),
            "a choice sends the id"
        );
        assert_eq!(find_server(&config, Some("id-b")), Ok(1));
        config.servers.remove(0);
        assert_eq!(
            find_server(&config, Some("id-b")),
            Ok(0),
            "the id follows the server when the list changes"
        );
        // A command that found "id-a" at place 0 before it was removed does nothing to "id-b".
        let engine = bot_engine(config.servers.clone());
        engine.live()[0].state = State::Running;
        assert!(matches!(running_server_command(&engine, 0, "id-a", "destroy"), Err(Reply::Text(text)) if text == LIST_MOVED));
        assert_eq!(
            send_rcon(
                &json!({ "data": { "options": [{ "name": "raw", "value": "DoExit" }] } }),
                &engine,
                0,
                "id-a"
            )
            .unwrap_err(),
            LIST_MOVED
        );
        assert!(engine.kill_as(0, "id-a").is_err());
        assert!(!engine.live()[0].cancel.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn discord_raw_rcon_never_contacts_a_stopped_profiles_saved_address() {
        let console = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        console.set_nonblocking(true).unwrap();
        let server = Server {
            endpoint: "stopped".into(),
            rcon_enabled: true,
            rcon_port: console.local_addr().unwrap().port(),
            rcon_password: "same".into(),
            ..Server::default()
        };
        let engine = Engine::new(
            Config {
                servers: vec![server],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        let request = json!({ "data": { "options": [{ "name": "raw", "value": "ListPlayers" }] } });
        assert!(send_rcon(&request, &engine, 0, "stopped").unwrap_err().contains("isn't running"));
        assert!(matches!(console.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock));
    }

    #[test]
    fn an_update_that_ends_at_once_is_reported_finished() {
        let (done, result) = std::sync::mpsc::channel();
        done.send(true).unwrap();
        let asked = Instant::now();
        assert_eq!(wait_for_update(&result, UPDATE_REPLY_LIMIT), "Update finished.");
        assert!(asked.elapsed() < Duration::from_secs(1), "no polling delay");
        let (done, result) = std::sync::mpsc::channel::<bool>();
        done.send(false).unwrap();
        assert!(wait_for_update(&result, UPDATE_REPLY_LIMIT).contains("didn't finish"));
        drop(done);
        assert!(wait_for_update(&result, UPDATE_REPLY_LIMIT).contains("stopped unexpectedly"));
        let (_still, result) = std::sync::mpsc::channel::<bool>();
        assert!(wait_for_update(&result, Duration::from_millis(10)).contains("still running"));
    }

    #[test]
    // Live has private fields, so it can't be built with an initializer here.
    #[allow(clippy::field_reassign_with_default)]
    fn the_status_board_keeps_inside_discords_embed_limits() {
        let embed_size = |fields: &[Value]| {
            discord_len(STATUS_TITLE)
                + fields
                    .iter()
                    .map(|f| discord_len(f["name"].as_str().unwrap()) + discord_len(f["value"].as_str().unwrap()))
                    .sum::<usize>()
        };
        // One huge name and version.
        let mut huge = named(&"N".repeat(5000), "", "");
        huge.ark_version = "9".repeat(3000);
        let fields = status_fields(
            &Config {
                servers: vec![huge],
                ..Config::default()
            },
            &[Live::default()],
        );
        assert!(fields
            .iter()
            .all(|f| discord_len(f["name"].as_str().unwrap()) <= MAX_FIELD_NAME
                && discord_len(f["value"].as_str().unwrap()) <= MAX_FIELD_VALUE));
        assert!(fields[0]["name"].as_str().unwrap().ends_with('\u{2026}'));
        // Twenty-four names just under the field limit add up past the embed limit.
        let servers: Vec<Server> = (0..24)
            .map(|i| named(&format!("{i:02}{}", "\u{1F995}".repeat(126)), "", ""))
            .collect();
        let live: Vec<Live> = (0..24).map(|_| Live::default()).collect();
        let fields = status_fields(
            &Config {
                servers,
                ..Config::default()
            },
            &live,
        );
        assert!(embed_size(&fields) <= MAX_EMBED_TEXT, "{}", embed_size(&fields));
        assert!(fields.len() < 25 && fields.len() > 2, "some servers fit, the rest are counted");
        let total = fields.last().unwrap()["value"].as_str().unwrap();
        assert!(total.ends_with(&format!("...and {} more not shown", 25 - fields.len())), "{total}");
        assert!(fields.iter().all(|f| discord_len(f["name"].as_str().unwrap()) <= MAX_FIELD_NAME));
        assert_eq!(clip("abc", 3), "abc");
        assert_eq!(clip("abcd", 3), "ab\u{2026}");
        // A job with no phase yet must not leave a blank value, which Discord rejects.
        let mut busy = Live::default();
        busy.state = State::Updating;
        busy.job = Some(crate::engine::Job::new(" "));
        let fields = status_fields(
            &Config {
                servers: vec![named("A", "", "")],
                ..Config::default()
            },
            &[busy],
        );
        assert_eq!(fields[0]["value"], State::Updating.label());
    }

    #[test]
    fn a_gone_id_never_falls_back_to_a_name_spelled_the_same() {
        let config = Config {
            servers: vec![Server {
                endpoint: "aaaabbbbccccdddd".into(),
                ..named("1111222233334444", "", "C:/one")
            }],
            ..Config::default()
        };
        assert!(
            find_server(&config, Some("1111222233334444")).is_err(),
            "that id is gone, whatever this server is called"
        );
        assert_eq!(find_server(&config, Some("aaaabbbbccccdddd")), Ok(0));
        // An older id of any form, such as a name-like one, is still only ever an id.
        let config = Config {
            servers: vec![Server {
                endpoint: "aaaabbbbccccdddd".into(),
                ..named("Island", "", "C:/Island")
            }],
            ..Config::default()
        };
        assert!(
            find_server(&config, Some("Island")).is_err(),
            "a gone legacy id spelled like this server's name"
        );
        assert_eq!(find_server(&config, Some("name:Island")), Ok(0), "a name is asked for as one");
        assert_eq!(
            server_choices(
                &Config {
                    servers: vec![named("Island", "", "")],
                    ..Config::default()
                },
                ""
            )[0]["value"],
            "name:Island",
            "a choice without an id is sent as a name"
        );
    }

    #[test]
    fn an_upload_checks_the_session_again_once_its_turn_comes() {
        let root = std::env::temp_dir().join(format!("hub-bot-revoked-{}", std::process::id()));
        let server = named("A", "a", &root.to_string_lossy());
        let engine = engine_with(server.clone());
        let refused = store_ini_if(&engine, &server, "Game.ini", "[x]\n", true, || Err(SESSION_OVER.to_string()));
        let written = server.ini_dir().join("Game.ini").exists();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(refused.unwrap_err(), SESSION_OVER);
        assert!(!written, "nothing was written after the bot was switched off");
    }

    #[test]
    fn an_upload_asks_again_after_its_reads_right_before_writing() {
        let root = std::env::temp_dir().join(format!("hub-bot-late-revoke-{}", std::process::id()));
        let server = named("A", "a", &root.to_string_lossy());
        let engine = engine_with(server.clone());
        // Allowed when its turn comes, switched off while it reads.
        let asked = std::sync::atomic::AtomicUsize::new(0);
        let commit = || {
            if asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                Ok(())
            } else {
                Err(SESSION_OVER.to_string())
            }
        };
        let refused = store_ini_if(&engine, &server, "Game.ini", "[x]\n", true, commit);
        let written = server.ini_dir().join("Game.ini").exists();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(refused.unwrap_err(), SESSION_OVER);
        assert!(!written, "nothing was written after the reads");
        assert_eq!(
            asked.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "asked after the turn and again before the write"
        );
    }

    #[test]
    fn an_older_id_that_looks_like_a_name_still_names_its_own_server() {
        let config = Config {
            servers: vec![
                Server {
                    endpoint: "aaaabbbbccccdddd".into(),
                    ..named("West", "", "C:/West")
                },
                Server {
                    endpoint: "name:West".into(),
                    ..named("East", "", "C:/East")
                },
            ],
            ..Config::default()
        };
        assert_eq!(find_server(&config, Some("name:West")), Ok(1), "the exact id wins over the name");
        assert_eq!(find_server(&config, Some("name: West")), Ok(0), "otherwise it is a name");
    }

    #[test]
    fn a_choice_sent_by_name_fits_discords_limit() {
        // No id, so the choice is sent as "name:" and the name, which takes it past 100 characters.
        let long = "N".repeat(MAX_CHOICE_CHARS - 2);
        let config = Config {
            servers: vec![named(&long, "", ""), named("Island", "", "")],
            ..Config::default()
        };
        let choices = server_choices(&config, "");
        assert_eq!(choices.len(), 1, "the choice that wouldn't fit is left out, not the whole list");
        assert!(choices
            .iter()
            .all(|c| c["value"].as_str().unwrap().chars().count() <= MAX_CHOICE_CHARS));
    }

    #[test]
    fn a_discord_update_never_holds_a_handler_while_it_waits() {
        let steamcmd = std::env::current_exe().unwrap().to_string_lossy().into_owned();
        let servers = vec![
            Server {
                folder: "C:/hub-w-a".into(),
                endpoint: "a".into(),
                ..Server::default()
            },
            Server {
                folder: "C:/hub-w-b".into(),
                endpoint: "b".into(),
                ..Server::default()
            },
        ];
        let engine = Engine::new(
            Config {
                servers,
                steamcmd_path: steamcmd,
                no_save: true,
                ..Config::default()
            },
            false,
        );
        engine.live()[1].state = State::Updating;
        let asked = Instant::now();
        let Ok(Reply::Later(first, rest)) = update_reply(&engine, 0, "a") else {
            panic!("a queued update answers at once and reports later")
        };
        assert!(asked.elapsed() < Duration::from_secs(1), "the handler is free at once");
        assert!(first.contains("waiting behind another"), "{first}");
        drop(rest);
        assert_eq!(
            UPDATE_WAITS.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a dropped wait gives its place back"
        );
    }

    #[test]
    fn reg_f2_discord_updates_a_running_server_through_a_countdown_restart() {
        let engine = bot_engine(vec![Server {
            endpoint: "a".into(),
            ..Server::default()
        }]);
        {
            let mut config = engine.config();
            config.restart_countdown = 5;
            config.skip_countdown_if_empty = false;
        }
        // The first answer, and whether it is followed by the result.
        let first = |engine: &Arc<Engine>| match run_command(&command("update", admin()), engine, &this_session()) {
            Reply::Text(text) => (text, false),
            Reply::Later(first, rest) => {
                drop(rest);
                (first, true)
            }
            _ => (String::new(), false),
        };
        engine.live()[0].state = State::Running;
        let (reply, later) = first(&engine);
        assert!(
            reply.starts_with("Players get a 5-minute warning, then the server saves, stops, updates and starts again."),
            "{reply}"
        );
        assert!(later && reply.ends_with("This message will show the result."), "{reply}");
        assert!(engine.live()[0].stop_after == Some(After::UpdateRestart));
        assert!(engine.cancel_countdown_as(0, "a"), "the countdown can be called off");
        engine.live()[0].state = State::Starting;
        assert_eq!(first(&engine).0, "The server is starting. Update it once it is running.");
        // The usual 15 minutes leave no time in the reply for the update: it says where to look, once.
        engine.config().restart_countdown = 15;
        engine.live()[0].state = State::Running;
        let (reply, later) = first(&engine);
        assert!(!later && reply.starts_with("Players get a 15-minute warning"), "{reply}");
        assert!(reply.ends_with("Check the app for the result."), "{reply}");
        engine.cancel_countdown_as(0, "a");
        // What the message is changed to once the update has ended, or not begun.
        let (done, result) = std::sync::mpsc::channel();
        done.send(true).unwrap();
        assert_eq!(running_update_result(&result, Duration::from_millis(10)), "Update finished.");
        drop(done);
        assert!(running_update_result(&result, Duration::from_millis(10)).contains("called off before it began"));
        let (_done, result) = std::sync::mpsc::channel::<bool>();
        assert!(running_update_result(&result, Duration::from_millis(10)).contains("hasn't finished yet"));
        // The others on its install are named.
        let shared = crate::paths::TestDir::new("f2-bot-install");
        std::fs::create_dir_all(&*shared).unwrap();
        let on_install = |endpoint: &str, name: &str| Server {
            endpoint: endpoint.into(),
            name: name.into(),
            folder: shared.to_string_lossy().into_owned(),
            ..Server::default()
        };
        let engine = bot_engine(vec![on_install("a", "Island"), on_install("b", "Center")]);
        engine.config().restart_countdown = 5;
        engine.live().iter_mut().for_each(|entry| entry.state = State::Running);
        let reply = match running_update_reply(&engine, 0, "a") {
            Ok(Reply::Text(text) | Reply::Later(text, _)) => text,
            _ => String::new(),
        };
        assert!(reply.contains(" Center shares its install and restarts with it."), "{reply}");
        engine.cancel_countdown_as(0, "a");
    }

    #[test]
    fn an_update_followup_keeps_its_slot_until_delivery_ends() {
        static ACTIVE: AtomicUsize = AtomicUsize::new(0);
        let flight = enter(&ACTIVE, 1).unwrap();
        let followup = UpdateFollowup {
            flight,
            wait: Box::new(|| "Finished".into()),
        };
        followup.deliver(|text| {
            assert_eq!(text, "Finished");
            assert!(enter(&ACTIVE, 1).is_none());
        });
        assert!(enter(&ACTIVE, 1).is_some());
    }

    #[test]
    fn sends_in_progress_are_capped_and_given_back() {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let held: Vec<_> = (0..3).map(|_| enter(&COUNT, 3).unwrap()).collect();
        assert!(enter(&COUNT, 3).is_none());
        drop(held);
        assert!(enter(&COUNT, 3).is_some());
        assert_eq!(COUNT.load(Ordering::Acquire), 0);
    }

    #[test]
    fn only_the_first_delivery_of_a_recent_discord_interaction_is_admitted() {
        let mut seen = SeenInteractions::default();
        let first = json!({ "id": "1" });
        assert!(!seen.admit(&json!({})));
        assert!(seen.admit(&first));
        assert!(!seen.admit(&first));
        for id in 2..=RECENT_INTERACTIONS + 1 {
            assert!(seen.admit(&json!({ "id": id.to_string() })));
        }
        assert_eq!(seen.ids.len(), RECENT_INTERACTIONS);
        assert!(!seen.admit(&json!({ "id": (RECENT_INTERACTIONS + 1).to_string() })));
        assert!(seen.admit(&first), "oldest entries expire when the bounded cache fills");
    }

    #[test]
    fn discord_refuses_stop_update_backup_and_destroy_on_a_moved_list() {
        // "id-a" was found at place 0, then removed, and "id-b" moved into that place.
        let engine = bot_engine(vec![Server {
            endpoint: "id-b".into(),
            ..Server::default()
        }]);
        let run = |name: &str| match act_on(&command(name, admin()), &engine, &this_session(), name, 0, "id-a") {
            Reply::Text(text) => text,
            _ => String::new(),
        };
        for state in [State::Running, State::Stopped] {
            engine.live()[0].state = state;
            for name in ["stop", "update", "fullbackup", "destroy", "kill", "start"] {
                assert_eq!(run(name), LIST_MOVED, "{name} while {state:?}");
            }
        }
        let live = &engine.live()[0];
        assert!(
            !live.backing_up && !live.cancel.load(std::sync::atomic::Ordering::Relaxed),
            "id-b was not touched"
        );
    }

    #[test]
    fn a_refused_acknowledgement_stops_the_command_but_a_timeout_does_not() {
        let ran = std::cell::Cell::new(0);
        let count = || ran.set(ran.get() + 1);
        assert!(
            run_after_defer(Err(ureq::Error::StatusCode(404)), count).is_none(),
            "an expired interaction"
        );
        assert!(
            run_after_defer(Err(ureq::Error::StatusCode(400)), count).is_none(),
            "already acknowledged"
        );
        assert_eq!(ran.get(), 0, "no side effect ran");
        assert!(run_after_defer(Err(ureq::Error::StatusCode(429)), count).is_none());
        assert_eq!(ran.get(), 0);
        assert!(run_after_defer(Err(ureq::Error::StatusCode(503)), count).is_some());
        assert!(run_after_defer(Ok(()), count).is_some());
        assert_eq!(ran.get(), 2);
    }

    #[cfg(windows)]
    #[test]
    fn uploads_to_one_file_are_written_and_queued_one_at_a_time() {
        let root = std::env::temp_dir().join(format!("hub-bot-turn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let server = named("A", "a", &root.to_string_lossy());
        let engine = upload_engine(server.clone(), &root);
        engine.live()[0].state = State::Running;
        let turn = crate::engine::lock(&engine.ini_turn);
        let (e, s) = (engine.clone(), server.clone());
        let upload = std::thread::spawn(move || {
            store_ini(
                &e, &s, "Game.ini", "[b]
",
            )
        });
        std::thread::sleep(Duration::from_millis(300));
        let early = server.ini_dir().join("Game.ini").exists();
        drop(turn);
        upload.join().unwrap().unwrap();
        assert_eq!(engine.config().servers[0].pending_files.len(), 1);
        let _ = std::fs::remove_dir_all(&root);
        assert!(!early, "an upload must wait for the one in progress");
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn an_upload_waits_out_file_work_on_the_install() {
        let root = std::env::temp_dir().join(format!("hub-bot-busy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let server = Server {
            endpoint: "a".into(),
            ..named("A", "a", &root.to_string_lossy())
        };
        let engine = upload_engine(server.clone(), &root);
        engine.add_server(named("B", "b", &root.to_string_lossy()));
        let path = server.ini_dir().join("Game.ini");
        // A restore holds the server; a move or backup of the twin's shared install counts too.
        for (at, busy) in [(0, State::Busy), (1, State::Installing)] {
            engine.live()[at].state = busy;
            assert!(store_ini(&engine, &server, "Game.ini", "[x]\n").is_err(), "{busy:?}");
            engine.live()[at].state = State::Stopped;
        }
        engine.live()[0].backing_up = true;
        assert!(
            store_ini(&engine, &server, "Game.ini", "[x]\n").is_err(),
            "a backup reading the files"
        );
        engine.live()[0].backing_up = false;
        assert!(!path.exists(), "nothing was written through file work");
        // A running twin rewrites the shared files on exit, so the upload waits for the next start too.
        engine.live()[1].state = State::Running;
        store_ini(&engine, &server, "Game.ini", "[x]\n").unwrap();
        assert!(path.is_file());
        assert_eq!(engine.config().servers[0].pending_files.len(), 1);
        assert_eq!(
            (engine.state_of(0), engine.state_of(1)),
            (Some(State::Stopped), Some(State::Running)),
            "given back afterwards"
        );
        assert!(!engine.live()[1].writing_settings);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_running_server_takes_no_file_work_while_its_settings_are_written() {
        let root = std::env::temp_dir().join(format!("hub-bot-running-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let server = Server {
            endpoint: "a".into(),
            ..named("A", "a", &root.to_string_lossy())
        };
        let engine = engine_with(server);
        engine.live()[0].state = State::Running;
        let (held, running) = engine.hold_for_settings(0, "a").unwrap();
        assert!(running && engine.live()[0].writing_settings);
        // It stops in the middle of the write: a move, restore or backup still can't begin.
        engine.live()[0].state = State::Stopped;
        assert!(!engine.hold_all(&[0]), "no move or restore");
        assert!(
            engine
                .backup_as(0, None, crate::engine::BackupKind::Timed)
                .is_err_and(|why| why.contains("already running")),
            "no backup"
        );
        assert!(engine.hold_for_settings(0, "a").is_err(), "no second write");
        engine.release_settings(&held);
        assert!(!engine.live()[0].writing_settings);
        assert_eq!(engine.state_of(0), Some(State::Stopped));
        assert!(engine.hold_all(&[0]), "free again");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_ini_upload_needs_a_real_install_folder() {
        let blank = named("A", "a", "");
        let engine = engine_with(blank.clone());
        assert!(store_ini(
            &engine, &blank, "Game.ini", "[x]
"
        )
        .is_err());
        assert!(!blank.ini_dir().exists(), "no relative settings folder may be created");
    }

    fn upload_root(tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("hub-bot-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    #[test]
    fn an_upload_that_is_not_the_right_ini_changes_nothing() {
        let root = upload_root("net06-refused");
        let mut server = Server {
            endpoint: "a".into(),
            ..named("A", "a", &root.to_string_lossy())
        };
        server.pending_files = vec![["Game.ini".into(), "[Waiting]\n".into()]];
        let engine = upload_engine(server.clone(), &root);
        let dir = server.ini_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let before = "[ServerSettings]\nXPMultiplier=3\n";
        std::fs::write(dir.join("GameUserSettings.ini"), before).unwrap();
        for (file, text) in [
            ("GameUserSettings.ini", ""),
            ("GameUserSettings.ini", "[2026.11.25] server log line\nnot an ini\n"),
            ("GameUserSettings.ini", "no section at all\nXPMultiplier=9\n"),
            (
                "GameUserSettings.ini",
                "[/script/shootergame.shootergamemode]\nMatingIntervalMultiplier=2\n",
            ),
            ("GameUserSettings.ini", "[ServerSettings]\0\nXPMultiplier=9\n"),
            ("Game.ini", "[ServerSettings]\nXPMultiplier=9\n[SessionSettings]\nSessionName=x\n"),
            ("Game.ini", "plain text"),
        ] {
            let why = store_ini(&engine, &server, file, text).unwrap_err();
            assert!(why.contains("was not replaced"), "{text:?} gave {why}");
        }
        assert_eq!(std::fs::read_to_string(dir.join("GameUserSettings.ini")).unwrap(), before);
        assert!(!dir.join("Game.ini").exists());
        assert!(
            crate::backup::list_settings(&server.backups_dir().join(crate::backup::SETTINGS_FOLDER)).is_empty(),
            "a refusal makes no copy"
        );
        assert_eq!(
            engine.config().servers[0].pending_files,
            server.pending_files,
            "the waiting edit is untouched"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_replaced_file_is_first_kept_in_a_settings_backup() {
        use std::io::Read;
        let root = upload_root("net06-copy");
        let server = Server {
            endpoint: "a".into(),
            ..named("A", "a", &root.to_string_lossy())
        };
        let engine = upload_engine(server.clone(), &root);
        let dir = server.ini_dir();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("GameUserSettings.ini"), "[ServerSettings]\nXPMultiplier=3\n").unwrap();
        std::fs::write(dir.join("Game.ini"), "[/script/shootergame.shootergamemode]\nX=1\n").unwrap();
        store_ini(&engine, &server, "GameUserSettings.ini", "[ServerSettings]\nXPMultiplier=5\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("GameUserSettings.ini")).unwrap(),
            "[ServerSettings]\nXPMultiplier=5\n"
        );
        let copies = crate::backup::list_settings(&server.backups_dir().join(crate::backup::SETTINGS_FOLDER));
        assert_eq!(copies.len(), 1, "the old files were kept before the upload replaced them");
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&copies[0].0).unwrap()).unwrap();
        let mut old = String::new();
        zip.by_name("GameUserSettings.ini").unwrap().read_to_string(&mut old).unwrap();
        assert_eq!(old, "[ServerSettings]\nXPMultiplier=3\n");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_upload_is_refused_when_the_old_file_cannot_be_kept() {
        let root = upload_root("net06-nocopy");
        // A file where the backup folder's parent should be, so no copy can be made.
        let blocker = root.join("blocker");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&blocker, "x").unwrap();
        let server = Server {
            endpoint: "a".into(),
            backup_dir: blocker.to_string_lossy().into(),
            ..named("A", "a", &root.to_string_lossy())
        };
        let engine = upload_engine(server.clone(), &root);
        let dir = server.ini_dir();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Game.ini"), "[Old]\n").unwrap();
        let why = store_ini(&engine, &server, "Game.ini", "[New]\n").unwrap_err();
        assert!(why.contains("was not replaced") && why.contains("copy"), "{why}");
        assert_eq!(std::fs::read_to_string(dir.join("Game.ini")).unwrap(), "[Old]\n");
        assert!(engine.config().servers[0].pending_files.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_upload_that_is_not_text_or_too_large_says_so() {
        assert!(ini_upload_text(&[0xFF, 0xFE, 0x00]).is_err(), "half a UTF-16 unit");
        assert!(
            ini_upload_text(&[b'[', b'a', 0x80, b']']).unwrap_err().contains("text"),
            "not UTF-8"
        );
        assert_eq!(
            ini_upload_text(b"\xEF\xBB\xBF[a]\r\nk=v\r\n").unwrap(),
            "[a]\r\nk=v\r\n",
            "a BOM is not part of the text"
        );
        assert_eq!(
            ini_upload_text(&[0xFF, 0xFE, b'[', 0, b'a', 0, b']', 0]).unwrap(),
            "[a]",
            "UTF-16 from Notepad"
        );
        let interaction = json!({ "data": { "options": [{ "name": "file", "value": "9" }], "resolved": { "attachments": { "9": { "url": format!("{ATTACHMENT_HOST}x"), "size": MAX_INI_BYTES + 1 } } } } });
        let engine = engine_with(named("A", "a", "C:/x"));
        let why = replace_ini(&interaction, &engine, &named("A", "a", "C:/x"), "Game.ini", || Ok(())).unwrap_err();
        assert!(why.contains("larger than"), "{why}");
    }

    /// A stopped server "a" with one settings file, and the file's path.
    fn with_ini(tag: &str, file: &str, bytes: &[u8]) -> (std::path::PathBuf, Server, Arc<Engine>, std::path::PathBuf) {
        let root = upload_root(tag);
        let server = Server {
            endpoint: "a".into(),
            ..named("A", "a", &root.to_string_lossy())
        };
        let engine = upload_engine(server.clone(), &root);
        std::fs::create_dir_all(server.ini_dir()).unwrap();
        let path = server.ini_dir().join(file);
        std::fs::write(&path, bytes).unwrap();
        (root, server, engine, path)
    }

    fn downloaded(engine: &Arc<Engine>, file: &'static str) -> String {
        match read_ini(engine, 0, "a", file) {
            Reply::File(_, bytes) => String::from_utf8(bytes).unwrap(),
            Reply::Text(text) => panic!("{text}"),
            Reply::Later(..) => panic!("a late answer"),
        }
    }

    #[test]
    fn only_an_administrator_changes_passwords_and_the_admin_list_with_an_upload() {
        let member = || json!({ "permissions": "0", "roles": [], "user": { "id": "8" } });
        let file = "GameUserSettings.ini";
        let kept =
            "[ServerSettings]\r\nServerPassword=one\r\nAdminListURL=https://example.invalid/a\r\nXPMultiplier=1\r\n[Mod]\r\nApiKey=abc\r\n";
        let (root, server, engine, path) = with_ini("member-secrets", file, kept.as_bytes());
        let upload = |who: Value, text: &str| store_upload(&command("set_gus_ini", who), &engine, &server, file, text, || Ok(()));
        let shown = downloaded(&engine, file);
        for (what, text) in [
            ("typed", shown.replace("ServerPassword=", "ServerPassword=two")),
            ("removed", shown.replace("ServerPassword=\r\n", "")),
            (
                "the admin list",
                shown.replace("AdminListURL=", "AdminListURL=https://example.invalid/b"),
            ),
            ("a mod's key", shown.replace("ApiKey=", "ApiKey=def")),
            ("odd case and spaces", shown.replace("[Mod]", " sPeCtAtOrPaSsWoRd \t= x\r\n[Mod]")),
            ("another section", format!("{shown}[New]\r\nServerAdminPassword=x\r\n")),
            ("the section twice", format!("{shown}[ServerSettings]\r\nServerPassword=x\r\n")),
            ("the line twice", shown.replace("[Mod]", "AdminListURL=x\r\n[Mod]")),
            ("a list mark", shown.replace("[Mod]", "+AdminListURL=x\r\n[Mod]")),
            (
                "split over two lines",
                shown.replace("[Mod]", "ServerAdmin\\\r\nPassword=x\r\n[Mod]"),
            ),
            // Neither line is protected by itself.
            (
                "the admin list split over two lines",
                shown.replace("[Mod]", "AdminList\\\r\nURL=x\r\n[Mod]"),
            ),
        ] {
            let why = upload(member(), &text).unwrap_err();
            assert!(why.contains("was not replaced"), "{what}: {why}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), kept, "{what}");
        }
        upload(member(), &shown.replace("XPMultiplier=1", "XPMultiplier=3")).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            kept.replace("XPMultiplier=1", "XPMultiplier=3"),
            "a role may still change the rest, and blanks keep what they hid"
        );
        upload(admin(), &shown.replace("ServerPassword=", "ServerPassword=two")).unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().contains("ServerPassword=two"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_member_cannot_add_lines_the_game_may_read_as_something_else() {
        let member = || json!({ "permissions": "0", "roles": [], "user": { "id": "8" } });
        let file = "GameUserSettings.ini";
        let kept = "[ServerSettings]\r\nServerPassword=one\r\nAdminListURL=https://example.invalid/a\r\nXPMultiplier=1\r\n\
            [SessionSettings]\r\nSessionName=[AU] Dodo Land | 5x | [PvE]\r\n[Odd]\r\nNote={kept} | as it is\r\n";
        let (root, server, engine, path) = with_ini("member-shapes", file, kept.as_bytes());
        let upload = |who: Value, text: &str| store_upload(&command("set_gus_ini", who), &engine, &server, file, text, || Ok(()));
        let shown = downloaded(&engine, file);
        let top = |line: &str| shown.replacen("ServerPassword=", &format!("{line}\r\nServerPassword="), 1);
        let end = |line: &str| format!("{shown}{line}\r\n");
        for (line, text) in [
            // Each of these is the same section to the Hub, and may be none to the game.
            (2, top("[ServerSettings")),
            (2, top(" [ServerSettings]")),
            (2, top("[[ServerSettings]]")),
            (2, top("[ServerSettings] ")),
            // Everything below it as one line, or a name put together from parts.
            (2, top("Junk={")),
            (9, end("AdminList{}URL=https://example.invalid/b")),
            // Another line to the game, and another section.
            (9, end("XPMultiplier=1|AdminListURL=https://example.invalid/b")),
            (2, top("Junk=1|[Junk]")),
            (9, end("Junk AdminListURL")),
        ] {
            let why = upload(member(), &text).unwrap_err();
            assert!(
                why.contains(&format!("Line {line} of the upload")) && why.contains("only a Discord administrator"),
                "{text}: {why}"
            );
            assert!(!why.contains("example.invalid"), "{why}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), kept, "{text}");
        }
        assert!(upload(member(), &end("XPMultiplier=1|ServerAdminPassword=x")).is_err());
        // The lines it had already stay, and what the settings of a real server hold goes through.
        let edited = shown
            .replace(
                "XPMultiplier=1",
                "XPMultiplier=3\r\nTamingSpeedMultiplier=2.0\r\nActiveMods=928793,929420",
            )
            .replace("5x | [PvE]", "10x | [PvE] | No wipes")
            + "[MessageOfTheDay]\r\nMessage=Welcome! Rules: [1] be kind | [2] no griefing = ban\r\nDuration=30\r\n";
        upload(member(), &edited).unwrap();
        let now = std::fs::read_to_string(&path).unwrap();
        assert!(now.contains("SessionName=[AU] Dodo Land | 10x | [PvE] | No wipes") && now.contains("Note={kept} | as it is"));
        assert!(now.contains("ServerPassword=one") && now.contains("[2] no griefing"));
        upload(admin(), &top("Junk={")).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_member_can_upload_an_ordinary_game_ini() {
        let member = || json!({ "permissions": "0", "roles": [], "user": { "id": "8" } });
        let kept = "[/Script/ShooterGame.ShooterGameMode]\r\nMatingIntervalMultiplier=1.0\r\n";
        let (root, server, engine, path) = with_ini("member-game", "Game.ini", kept.as_bytes());
        let new = "[/Script/ShooterGame.ShooterGameMode]\r\nMatingIntervalMultiplier=0.5\r\n\
            PerLevelStatsMultiplier_Player[0]=1.5\r\nItemStatClamps[1]=19800\r\n\
            LevelExperienceRampOverrides=(ExperiencePointsForLevel[0]=1,ExperiencePointsForLevel[1]=5)\r\n\
            OverridePlayerLevelEngramPoints=8\r\n\
            ConfigOverrideItemMaxQuantity=(ItemClassString=\"PrimalItemResource_Metal_C\",Quantity=(MaxItemQuantity=600,bIgnoreMultiplier=true))\r\n\
            ConfigOverrideItemCraftingCosts=(ItemClassString=\"PrimalItem_WeaponStoneHatchet_C\",BaseCraftingResourceRequirements=((ResourceItemTypeString=\"PrimalItemResource_Thatch_C\",BaseResourceRequirement=1.0,bCraftingRequireExactResourceType=false)))\r\n\
            ConfigAddNPCSpawnEntriesContainer=(NPCSpawnEntriesContainerClassString=\"DinoSpawnEntriesBeach_C\",NPCSpawnEntries=((AnEntryName=\"Dodos (5)\",EntryWeight=0.1,NPCsToSpawnStrings=(\"Dodo_Character_BP_C\"))))\r\n\
            [/Game/Mods/Example/Settings.Settings_C]\r\nColour=<RichColor Color=\"1, 0, 0, 1\">Red</>\r\n";
        let done = store_upload(&command("set_game_ini", member()), &engine, &server, "Game.ini", new, || Ok(()));
        assert!(done.is_ok(), "{done:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), new);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_round_trip_changes_nothing_but_the_edit() {
        let old = "[/script/shootergame.shootergamemode]\r\n\
            PreventDinoTameClassNames=\"Monkey_Character_BP_C\"\r\n\
            PreventDinoTameClassNames=\"Turkey_Character_BP_C\"\r\n\
            PreventDinoTameClassNames=\"Dodo_Character_BP_C\"\r\n\
            bPassiveDefensesDamageRiderlessDinos=True\r\n\
            OverrideNamedEngramEntries=(EngramClassName=\"EngramEntry_TekKey_C\",EngramHidden=True)\r\n\
            OverrideNamedEngramEntries=(EngramClassName=\"EngramEntry_Compass_C\",EngramHidden=True)\r\n\
            ConfigOverrideItemMaxQuantity=(ItemClassString=\"PrimalItem_Author_C\",Quantity=(MaxItemQuantity=5,bIgnoreMultiplier=true))\r\n\
            Motd=Welcome, ask a key holder = admin\r\n\
            ; a pass note=kept\r\n\
            MatingIntervalMultiplier=1.0";
        let (root, server, engine, path) = with_ini("net07-trip", "Game.ini", old.as_bytes());
        let shown = downloaded(&engine, "Game.ini");
        assert!(
            shown.contains("Turkey_Character_BP_C") && shown.contains("bPassiveDefensesDamageRiderlessDinos=True"),
            "nothing secret is hidden: {shown}"
        );
        store_ini(&engine, &server, "Game.ini", &shown.replace("Multiplier=1.0", "Multiplier=0.5")).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            old.replace("Multiplier=1.0", "Multiplier=0.5")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn repeated_secrets_each_get_their_own_value_back_or_the_upload_is_refused() {
        let old = "[ServerSettings]\r\nServerPassword=first\r\nServerPassword=second\r\nXPMultiplier=1\r\n\
            [Bridge]\r\nTokens=t-one\r\nTokens=t-two\r\nTokens=t-three\r\nLinks=plain\r\nLinks=https://discord.com/api/webhooks/9/w\r\nSame=https://discord.com/api/webhooks/1/s\r\nEmptyKey=\r\n\
            [bridge]\r\nTokens=t-four\r\n[Other]\r\nTokens=elsewhere\r\n";
        let (root, server, engine, path) = with_ini("net07-repeat", "GameUserSettings.ini", old.as_bytes());
        let shown = downloaded(&engine, "GameUserSettings.ini");
        for secret in ["first", "second", "t-one", "t-two", "t-three", "t-four", "elsewhere", "webhooks"] {
            assert!(!shown.contains(secret), "{secret} reached the download: {shown}");
        }
        let edited = shown.replace("XPMultiplier=1", "XPMultiplier=2");
        store_ini(&engine, &server, "GameUserSettings.ini", &edited).unwrap();
        let now = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            now,
            old.replace("XPMultiplier=1", "XPMultiplier=2"),
            "every copy has its own value again"
        );
        // One of several hidden lines taken out: which one can't be told, so nothing is guessed.
        let why = store_ini(&engine, &server, "GameUserSettings.ini", &edited.replacen("Tokens=\r\n", "", 1)).unwrap_err();
        assert!(
            why.contains("was not replaced") && why.contains("Tokens") && !why.contains("t-one"),
            "{why}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), now);
        // All typed, or the whole setting taken out, is clear.
        let typed = edited
            .replacen("Tokens=\r\nTokens=\r\nTokens=\r\n", "Tokens=x\r\n", 1)
            .replace("[bridge]\r\nTokens=\r\n", "");
        store_ini(&engine, &server, "GameUserSettings.ini", &typed).unwrap();
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("[Bridge]\r\nTokens=x\r\nLinks=plain\r\nLinks=https://discord.com/api/webhooks/9/w\r\n"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_utf16_file_comes_back_whole_and_in_its_own_encoding() {
        let old = "[ServerSettings]\r\nServerAdminPassword=pässwörd\r\nXPMultiplier=1\r\n[SessionSettings]\r\nSessionName=Café 恐竜\r\n";
        let (root, server, engine, path) = with_ini("net07-utf16", "GameUserSettings.ini", &crate::ini::encode_like(&[0xFF, 0xFE], old));
        let shown = downloaded(&engine, "GameUserSettings.ini");
        assert!(shown.contains("Café 恐竜") && !shown.contains("pässwörd"));
        store_ini(
            &engine,
            &server,
            "GameUserSettings.ini",
            &shown.replace("XPMultiplier=1", "XPMultiplier=2"),
        )
        .unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            crate::ini::encode_like(&[0xFF, 0xFE], &old.replace("XPMultiplier=1", "XPMultiplier=2"))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_file_that_cannot_be_read_whole_is_not_sent() {
        let (root, _, engine, _) = with_ini("net07-ansi", "Game.ini", b"[S]\nName=Caf\xe9\n");
        assert!(
            matches!(read_ini(&engine, 0, "a", "Game.ini"), Reply::Text(why) if why.contains("UTF-8")),
            "a download with a lost character could be uploaded again"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn a_round_trip_keeps_the_edits_that_wait_for_the_next_start() {
        let (root, server, engine, path) = with_ini(
            "net06-waiting",
            "GameUserSettings.ini",
            b"[ServerSettings]\nXPMultiplier=1\nTamingSpeedMultiplier=1\n",
        );
        engine.live()[0].state = State::Running;
        let waiting = [
            ["GameUserSettings.ini", "ServerSettings", "XPMultiplier", "7"],
            ["GameUserSettings.ini", "Mod", "ApiKey", "waiting-key"],
            ["Game.ini", "S", "Other", "1"],
        ]
        .map(|e| e.map(String::from));
        engine.config().servers[0].pending_ini = waiting.to_vec();
        let shown = downloaded(&engine, "GameUserSettings.ini");
        assert!(
            shown.contains("XPMultiplier=7") && !shown.contains("waiting-key"),
            "the download is what the next start would use: {shown}"
        );
        store_ini(
            &engine,
            &server,
            "GameUserSettings.ini",
            &shown.replace("TamingSpeedMultiplier=1", "TamingSpeedMultiplier=3"),
        )
        .unwrap();
        let expected = "[ServerSettings]\nXPMultiplier=7\nTamingSpeedMultiplier=3\n[Mod]\nApiKey=waiting-key\n";
        let kept = std::fs::read_to_string(&path).unwrap();
        let queued = engine.config().servers[0].clone();
        assert_eq!(
            kept.lines().filter(|l| !l.is_empty()).collect::<Vec<_>>(),
            expected.lines().collect::<Vec<_>>()
        );
        assert_eq!(
            queued.pending_files,
            [["GameUserSettings.ini".to_string(), kept]],
            "the running game rewrites its file, so it waits whole"
        );
        assert_eq!(queued.pending_ini, [waiting[2].clone()], "another file's edits stay");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn what_an_upload_replaces_is_kept_with_its_backup_however_many_follow() {
        let (root, server, engine, _) = with_ini("net06-kept", "Game.ini", b"[S]\nA=0\n");
        engine.live()[0].state = State::Running;
        let waiting = ["Game.ini", "S", "B", "waiting"].map(String::from);
        engine.config().servers[0].pending_ini = vec![waiting.clone()];
        let folder = server.backups_dir().join(crate::backup::SETTINGS_FOLDER);
        store_ini(&engine, &server, "Game.ini", "[S]\nA=1\n").unwrap();
        let first = crate::backup::list_settings(&folder)[0].0.clone();
        let note = crate::config::QueuedEdits::load(&crate::backup::settings_queue_note(&first)).unwrap();
        assert_eq!(
            note.profiles.get("a").map(|edits| edits.ini.clone()),
            Some(vec![waiting]),
            "restoring that copy brings back the edit that waited"
        );
        // Three of the scheduled kind, whose next run keeps three.
        let scheduled = || {
            crate::backup::create_settings(&[("Game.ini", server.ini_dir().join("Game.ini"))], &folder, 3)
                .unwrap()
                .unwrap()
        };
        let mut kept: Vec<_> = (0..3).map(|_| scheduled()).collect();
        for n in 2..=14 {
            store_ini(&engine, &server, "Game.ini", &format!("[S]\nA={n}\n")).unwrap();
        }
        kept.remove(0);
        kept.push(scheduled());
        let found: Vec<_> = crate::backup::list_settings(&folder).into_iter().map(|(path, _)| path).collect();
        assert!(
            kept.iter().all(|path| found.contains(path)),
            "no upload pushes a scheduled copy out: {found:?}"
        );
        assert_eq!(
            found.len() - kept.len(),
            10,
            "and the newest uploads' copies can be restored too: {found:?}"
        );
        // Its name may be in use again, as these are all made in one second.
        let notes = found
            .iter()
            .map(|path| crate::config::QueuedEdits::load(&crate::backup::settings_queue_note(path)).unwrap());
        assert!(
            notes
                .into_iter()
                .all(|note| note.profiles.values().all(|edits| edits.ini.is_empty())),
            "the oldest went with its note"
        );
        let moved = root.join("moved");
        assert_eq!(
            crate::backup::move_all(&server.backups_dir(), &moved).unwrap(),
            13,
            "both kinds move"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn an_upload_names_the_waiting_changes_it_replaced() {
        let file = "GameUserSettings.ini";
        let disk = "[ServerSettings]\nXPMultiplier=1\nTamingSpeedMultiplier=1\nHarvestAmountMultiplier=1\n[Mod]\nApiKey=abc\n";
        let (root, server, engine, path) = with_ini("waiting-named", file, disk.as_bytes());
        let row = |section: &str, key: &str, value: &str| [file, section, key, value].map(String::from);
        let upload = |text: &str| store_upload(&command("set_gus_ini", admin()), &engine, &server, file, text, || Ok(())).unwrap();
        let plain = "GameUserSettings.ini replaced. Restart the server to use it.";
        assert_eq!(upload(&disk.replace("XPMultiplier=1", "XPMultiplier=2")), plain, "nothing waited");

        std::fs::write(&path, disk).unwrap();
        engine.config().servers[0].pending_ini = vec![
            row("ServerSettings", "XPMultiplier", "7"),
            row("ServerSettings", "TamingSpeedMultiplier", "3"),
            row("ServerSettings", "HarvestAmountMultiplier", "4"),
            // The start never uses this one.
            row("ServerSettings", "ServerPassword", "hush-join"),
            row("Mod", "ApiKey", "hush-key"),
            row("Mod", "Odd_*Name", "hush-odd"),
            row("Mod", "Loot_Scale", "9"),
        ];
        // It keeps the waiting harvest rate, changes one and drops the others.
        let said = upload("[ServerSettings]\nXPMultiplier=2\nTamingSpeedMultiplier=1\nHarvestAmountMultiplier=4\n[Mod]\nApiKey=other\n");
        assert_eq!(
            said,
            format!(
                "{plain} This upload also replaced 5 changes that were waiting for the next start: Loot\\_Scale, \
                 Taming Speed Multiplier, XP Multiplier and 2 private or unknown settings. \
                 The settings backup made just before this upload keeps what was replaced."
            )
        );
        assert!(!said.contains("hush"), "{said}");

        // An upload that holds what waited replaced nothing.
        engine.config().servers[0].pending_ini = vec![row("ServerSettings", "XPMultiplier", "7")];
        assert_eq!(upload(&disk.replace("XPMultiplier=1", "XPMultiplier=7")), plain);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn an_upload_over_a_waiting_file_says_what_it_replaced() {
        let file = "Game.ini";
        let (root, server, engine, path) = with_ini("waiting-file", file, b"[Mod]\nA=1\nB=1\n");
        let upload = |text: &str| store_upload(&command("set_game_ini", admin()), &engine, &server, file, text, || Ok(())).unwrap();
        let wait_for = |text: &str| engine.config().servers[0].pending_files = vec![[file.to_string(), text.to_string()]];
        wait_for("[Mod]\nA=5\nB=1\n");
        let said = upload("[Mod]\nA=2\nB=3\n");
        assert!(
            said.contains("replaced 1 change that was waiting for the next start: A. The settings backup"),
            "{said}"
        );

        std::fs::write(&path, "[Mod]\nA=2\n").unwrap();
        // Many are cut short, and the reply stays one Discord takes.
        let long: String = (0..60).map(|n| format!("{}{n}=1\n", "Setting".repeat(6))).collect();
        wait_for(&format!("[Mod]\n{long}"));
        let said = upload("[Mod]\nA=2\n");
        assert!(said.contains("replaced 61 changes"), "the 60 lines and the A it took out: {said}");
        assert!(
            said.contains(" and 56 more. The settings backup") && said.chars().count() < 900,
            "{}: {said}",
            said.chars().count()
        );

        // Written to disk as well as queued, so which lines were new can't be told.
        std::fs::write(&path, "[Mod]\nA=8\n").unwrap();
        wait_for("[Mod]\nA=8\n");
        let said = upload("[Mod]\nA=9\n");
        assert!(
            said.contains("replaced an earlier version of the file that was waiting for the next start."),
            "{said}"
        );

        // The game can't read what is on disk, so what waited can't be compared.
        std::fs::write(&path, b"[Mod]\nA=\xff\xfe\xff\n").unwrap();
        engine.config().servers[0].pending_files.clear();
        engine.config().servers[0].pending_ini = vec![[file, "Mod", "A", "3"].map(String::from)];
        let said = upload("[Mod]\nA=9\n");
        assert!(said.contains("They could not be read, so they are not named."), "{said}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn an_upload_that_keeps_a_single_change_still_tells_of_the_waiting_file() {
        let file = "Game.ini";
        let (root, server, engine, path) = with_ini("waiting-under-single", file, b"");
        let upload = |text: &str| store_upload(&command("set_game_ini", admin()), &engine, &server, file, text, || Ok(())).unwrap();
        let wait_for = |text: &str| engine.config().servers[0].pending_files = vec![[file.to_string(), text.to_string()]];
        let single = |key: &str, value: &str| [file, "Mod", key, value].map(String::from);
        // A single change on top of a file that is on disk already is kept, and that file is still replaced.
        std::fs::write(&path, "[Mod]\nA=1\nB=1\n").unwrap();
        wait_for("[Mod]\nA=1\nB=1\n");
        engine.config().servers[0].pending_ini = vec![single("B", "2")];
        let said = upload("[Mod]\nA=3\nB=2\n");
        assert!(
            said.contains("replaced an earlier version of the file that was waiting for the next start."),
            "{said}"
        );
        assert!(!said.contains("change that was"), "{said}");
        std::fs::write(&path, "[Mod]\nA=1\nB=1\n").unwrap();
        wait_for("[Mod]\nA=1\nB=1\n");
        engine.config().servers[0].pending_ini = vec![single("B", "2")];
        let said = upload("[Mod]\nA=3\nB=4\n");
        assert!(
            said.contains("replaced 1 change that was waiting for the next start: B. It also replaced an earlier version of the file"),
            "{said}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn an_upload_the_game_reads_the_same_replaced_nothing() {
        let file = "Game.ini";
        let (root, server, engine, path) = with_ini("waiting-same", file, b"");
        let upload = |text: &str| store_upload(&command("set_game_ini", admin()), &engine, &server, file, text, || Ok(())).unwrap();
        let wait_for = |text: &str| engine.config().servers[0].pending_files = vec![[file.to_string(), text.to_string()]];
        // What the game would use is the same: the last of two lines, a comment, a list entry with or without its mark.
        let plain = "Game.ini replaced. Restart the server to use it.";
        let list = "OverrideNamedEngramEntries=(EngramClassName=\"X\")";
        for (disk, waiting, next) in [
            ("A=1\n", "A=1\nA=2\n".to_string(), "A=2\n".to_string()),
            (";A=1\nB=1\n", ";A=2\nB=1\n".into(), ";A=3\nB=1\n".into()),
            (
                "B=1\n",
                format!("B=1\n+{list}\n"),
                format!("B=1\n{list}\n{}\n", list.replace('X', "Y")),
            ),
        ] {
            std::fs::write(&path, format!("[Mod]\n{disk}")).unwrap();
            wait_for(&format!("[Mod]\n{waiting}"));
            assert_eq!(upload(&format!("[Mod]\n{next}")), plain, "{waiting}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn a_setting_private_by_its_name_is_only_counted() {
        let file = "Game.ini";
        let (root, server, engine, path) = with_ini("waiting-private", file, b"");
        let upload = |text: &str| store_upload(&command("set_game_ini", admin()), &engine, &server, file, text, || Ok(())).unwrap();
        let single = |key: &str, value: &str| [file, "Mod", key, value].map(String::from);
        // A name that is private by itself is only counted, also when its value is a switch.
        std::fs::write(&path, "[Mod]\nB=1\n").unwrap();
        engine.config().servers[0].pending_ini = vec![single("ApiKey", "True")];
        let said = upload("[Mod]\nB=1\nApiKey=False\n");
        assert!(said.contains("1 private or unknown setting.") && !said.contains("ApiKey"), "{said}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn short_numbers_and_secrets_inside_values_are_hidden_and_come_back() {
        let old = "[Mod]\nRconPass=1234\nApiKey=83720\nOptions=(Url=\"x\",Token=\"t9z\")\nDb=mysql://user:pa5@host/db\nArgs=-apikey=q1\nOther=api_key:q2\nLogin=MyPassword1\nCheck=PWD:q3\nHush=a secret q4\nQuery=https://x/?key=q5\nFlag=True\nCount=7\nSite=https://ark.example/\nItem=PrimalItem_TekKey_C\n";
        let (root, server, engine, path) = with_ini("net07-inside", "Game.ini", old.as_bytes());
        let shown = downloaded(&engine, "Game.ini");
        for secret in ["1234", "83720", "t9z", "pa5", "q1", "q2", "MyPassword1", "q3", "q4", "q5"] {
            assert!(!shown.contains(secret), "{secret} reached the download: {shown}");
        }
        assert!(
            ["Flag=True", "Count=7", "Site=https://ark.example/", "Item=PrimalItem_TekKey_C"]
                .iter()
                .all(|line| shown.contains(line)),
            "{shown}"
        );
        store_ini(&engine, &server, "Game.ini", &shown.replace("Count=7", "Count=8")).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), old.replace("Count=7", "Count=8"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn failed_uploads_keep_no_more_copies_than_others() {
        let (root, server, engine, _) = with_ini("net06-failing", "Game.ini", b"[S]\nA=0\n");
        engine.live()[0].state = State::Running;
        engine.fail_saves.store(true, std::sync::atomic::Ordering::SeqCst);
        for n in 1..=13 {
            store_ini(&engine, &server, "Game.ini", &format!("[S]\nA={n}\n")).unwrap_err();
        }
        assert_eq!(
            crate::backup::list_settings(&server.backups_dir().join(crate::backup::SETTINGS_FOLDER)).len(),
            10
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_upload_that_cannot_be_queued_puts_everything_back() {
        let (root, server, engine, path) = with_ini("net06-undone", "Game.ini", b"[Before]\n");
        engine.live()[0].state = State::Running;
        engine.fail_saves.store(true, std::sync::atomic::Ordering::SeqCst);
        let why = store_ini(&engine, &server, "Game.ini", "[Upload]\nA=1\n").unwrap_err();
        assert!(why.contains("was not replaced"), "{why}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[Before]\n");
        assert!(engine.config().servers[0].pending_files.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_small_attachment_that_unpacks_large_is_refused() {
        use std::io::{Read, Write};
        // The zip crate's deflate stream, in gzip's own wrapping (RFC 1952).
        let plain = vec![b'x'; 4 * MAX_INI_BYTES as usize];
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        zip.start_file(
            "x",
            zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated),
        )
        .unwrap();
        zip.write_all(&plain).unwrap();
        let mut zip = zip::ZipArchive::new(zip.finish().unwrap()).unwrap();
        let mut entry = zip.by_index_raw(0).unwrap();
        let crc = entry.crc32();
        let mut gzip = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
        entry.read_to_end(&mut gzip).unwrap();
        gzip.extend_from_slice(&crc.to_le_bytes());
        gzip.extend_from_slice(&(plain.len() as u32).to_le_bytes());
        assert!(gzip.len() < MAX_INI_BYTES as usize / 10);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/Game.ini", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0u8; 4096]);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                gzip.len()
            );
            let _ = stream.write_all(&gzip);
        });
        let fetched = fetch_ini_with(&mock_http(), &url, "Game.ini");
        server.join().unwrap();
        assert!(
            fetched.as_ref().is_err_and(|why| why.contains("larger than")),
            "{:?}",
            fetched.map(|bytes| bytes.len())
        );
    }

    #[test]
    fn a_missing_game_ini_says_so_instead_of_sending_an_empty_file() {
        let root = upload_root("net08");
        let server = Server {
            endpoint: "a".into(),
            ..named("A", "a", &root.to_string_lossy())
        };
        let engine = engine_with(server.clone());
        match read_ini(&engine, 0, "a", "Game.ini") {
            Reply::Text(text) => assert!(text.contains("doesn't exist yet"), "{text}"),
            _ => panic!("an empty attachment was sent"),
        }
        std::fs::create_dir_all(server.ini_dir()).unwrap();
        std::fs::write(server.ini_dir().join("Game.ini"), "[x]\nA=1\n").unwrap();
        assert!(matches!(read_ini(&engine, 0, "a", "Game.ini"), Reply::File("Game.ini", bytes) if !bytes.is_empty()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn discord_lists_servers_in_the_apps_tab_order() {
        let first = Server {
            endpoint: "a".into(),
            tab_order: 1,
            ..named("Island", "a", "C:/a")
        };
        let second = Server {
            endpoint: "b".into(),
            tab_order: 0,
            ..named("Ragnarok", "b", "C:/b")
        };
        let engine = bot_engine(vec![first, second]);
        let fields = status_fields(&engine.config(), &engine.live());
        assert!(
            fields[0]["name"].as_str().unwrap().contains("Ragnarok") && fields[1]["name"].as_str().unwrap().contains("Island"),
            "{fields:?}"
        );
        let Reply::Text(list) = run_command(&command("list", admin()), &engine, &this_session()) else {
            panic!("no list")
        };
        let lines: Vec<&str> = list.lines().collect();
        assert!(
            lines[0].starts_with("1. ") && lines[0].contains("Ragnarok") && lines[0].contains("id b"),
            "{list}"
        );
        assert!(
            lines[1].starts_with("2. ") && lines[1].contains("Island") && lines[1].contains("id a"),
            "{list}"
        );
    }

    #[test]
    fn a_post_whose_answer_was_lost_is_recognised_when_sent_again() {
        let kept = serde_json::to_string(&Board {
            nonce: "ash1".into(),
            ..Board::default()
        })
        .unwrap();
        assert_eq!(serde_json::from_str::<Board>(&kept).unwrap().nonce, "ash1", "kept across a restart");
        assert_eq!(
            serde_json::from_str::<Board>("{\"channel\":\"1\",\"message\":\"2\"}")
                .unwrap()
                .nonce,
            "",
            "a file from before has none"
        );
        let engine = bot_engine(vec![Server {
            endpoint: "a".into(),
            ..named("Island", "a", "C:/a")
        }]);
        engine.config().status_channel = "77".into();
        // Discord took the first post but its answer was lost; the second gets that first message back.
        let (api, discord) = stand_in_api(vec![(0, ""), (200, r#"{"id":"5"}"#), (429, r#"{"retry_after":0.1}"#), (200, "{}")]);
        let mut board = Board::default();
        let client = mock_http();
        update_status(&client, &api, "t", &engine, &mut board);
        assert!(board.message.is_empty() && !board.nonce.is_empty());
        update_status(&client, &api, "t", &engine, &mut board);
        assert_eq!((board.message.as_str(), board.nonce.as_str()), ("5", ""));
        // That message shows what the first post said, so it is edited at once, and again after a rate limit's wait.
        update_status(&client, &api, "t", &engine, &mut board);
        update_status(&client, &api, "t", &engine, &mut board);
        let said = discord.join().unwrap();
        let heads: Vec<&str> = said.iter().map(|(head, _)| head.as_str()).collect();
        assert_eq!(
            heads,
            [
                "POST /channels/77/messages",
                "POST /channels/77/messages",
                "PATCH /channels/77/messages/5",
                "PATCH /channels/77/messages/5"
            ]
        );
        let nonce = said[0].1["nonce"].as_str().unwrap();
        assert!(!nonce.is_empty() && nonce.len() <= 25, "Discord's limit");
        assert_eq!(
            (said[1].1["nonce"].as_str(), said[1].1["enforce_nonce"].as_bool()),
            (Some(nonce), Some(true)),
            "Discord tells it is the same post"
        );
    }

    fn mock_http() -> ureq::Agent {
        ureq::Agent::config_builder().proxy(None).max_redirects(0).build().into()
    }

    /// A stand-in for Discord's API: answers each request with the next status and body (status 0 hangs up), and
    /// hands back what was asked. It closes after the last answer, or ten seconds.
    fn stand_in_api(answers: Vec<(u16, &'static str)>) -> (String, thread::JoinHandle<Vec<(String, Value)>>) {
        use std::io::{BufRead, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        let asked = thread::spawn(move || {
            let (mut asked, until) = (Vec::new(), Instant::now() + Duration::from_secs(10));
            for (status, body) in answers {
                let stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(_) if Instant::now() < until => thread::sleep(Duration::from_millis(10)),
                        Err(_) => return asked,
                    }
                };
                stream.set_nonblocking(false).unwrap();
                let mut reader = std::io::BufReader::new(stream);
                let mut lines: Vec<String> = Vec::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() <= 2 {
                        break;
                    }
                    lines.push(line.trim_end().to_string());
                }
                let length = lines.iter().find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|n| n.trim().parse::<usize>().unwrap())
                });
                let mut sent = vec![0; length.unwrap_or(0)];
                reader.read_exact(&mut sent).unwrap();
                asked.push((
                    lines[0].trim_end_matches(" HTTP/1.1").to_string(),
                    serde_json::from_slice(&sent).unwrap_or_default(),
                ));
                if status != 0 {
                    let _ = write!(
                        reader.get_mut(),
                        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
            }
            asked
        });
        (api, asked)
    }

    #[test]
    fn a_board_that_only_changed_its_time_is_not_edited() {
        let engine = bot_engine(vec![Server {
            endpoint: "a".into(),
            ..named("Island", "a", "C:/a")
        }]);
        engine.config().status_channel = "78".into();
        let (api, discord) = stand_in_api(vec![(200, r#"{"id":"6"}"#), (200, "{}")]);
        let mut board = Board::default();
        let client = mock_http();
        for _ in 0..3 {
            update_status(&client, &api, "t", &engine, &mut board);
            thread::sleep(Duration::from_millis(5)); // the time on it moves on
        }
        engine.live()[0].state = State::Running;
        update_status(&client, &api, "t", &engine, &mut board);
        let heads: Vec<String> = discord.join().unwrap().into_iter().map(|(head, _)| head).collect();
        assert_eq!(
            heads,
            ["POST /channels/78/messages", "PATCH /channels/78/messages/6"],
            "only a change is sent"
        );
    }

    #[test]
    fn a_command_whose_acknowledgement_never_reached_discord_does_not_run() {
        use std::io::ErrorKind::{ConnectionRefused, ConnectionReset, HostUnreachable, NetworkUnreachable};
        let ran = std::cell::Cell::new(0);
        let count = || ran.set(ran.get() + 1);
        let io = |code| ureq::Error::Io(std::io::Error::from_raw_os_error(code));
        let kind = |kind: std::io::ErrorKind| ureq::Error::Io(kind.into());
        // Lookup and connect deadlines, no such host, refused, unreachable.
        // WSAHOST_NOT_FOUND, WSATRY_AGAIN, refused, network and host unreachable.
        let winsock: &[i32] = if cfg!(windows) { &[11001, 11002, 10061, 10051, 10065] } else { &[] };
        let never = [
            ureq::Error::Timeout(ureq::Timeout::Connect),
            ureq::Error::Timeout(ureq::Timeout::Resolve),
            ureq::Error::HostNotFound,
            ureq::Error::ConnectionFailed,
            kind(ConnectionRefused),
            kind(NetworkUnreachable),
            kind(HostUnreachable),
        ];
        for never in never.into_iter().chain(winsock.iter().map(|&code| io(code))) {
            let what = never.to_string();
            assert!(run_after_defer(Err(never), count).is_none(), "{what}");
        }
        // Nothing listens there, as when a firewall refuses it. A port given back could be another test's by now.
        let closed = "127.0.0.1:1";
        let began = Instant::now();
        assert!(run_after_defer(defer(&format!("http://{closed}/callback")), count).is_none());
        assert!(run_after_defer(defer(&format!("https://{closed}/callback")), count).is_none());
        assert!(run_after_defer(Err(ureq::Error::StatusCode(307)), count).is_none());
        assert!(began.elapsed() < CALLBACK_LIMIT + Duration::from_millis(500));
        assert_eq!(ran.get(), 0);
        assert!(
            run_after_defer(Err(ureq::Error::Timeout(ureq::Timeout::Global)), count).is_some(),
            "a slow answer proves nothing"
        );
        assert!(
            run_after_defer(Err(kind(ConnectionReset)), count).is_some(),
            "nor does a connection that was cut"
        );
        #[cfg(windows)]
        assert!(run_after_defer(Err(io(10054)), count).is_some(), "WSAECONNRESET");
        // Winsock's lookup numbers mean something else elsewhere.
        #[cfg(not(windows))]
        assert!(run_after_defer(Err(io(11001)), count).is_some());
    }

    #[test]
    fn a_slow_lookup_counts_as_a_lookup_not_as_a_slow_answer() {
        use ureq::unversioned::{
            resolver::{ResolvedSocketAddrs, Resolver},
            transport::{DefaultConnector, NextTimeout},
        };
        #[derive(Debug)]
        struct NeverAnswers;
        impl Resolver for NeverAnswers {
            fn resolve(
                &self,
                _: &ureq::http::Uri,
                _: &ureq::config::Config,
                timeout: NextTimeout,
            ) -> Result<ResolvedSocketAddrs, ureq::Error> {
                thread::sleep(*timeout.after);
                Err(ureq::Error::Timeout(timeout.reason))
            }
        }
        let agent = ureq::Agent::with_parts(crate::net::http().config().clone(), DefaultConnector::default(), NeverAnswers);
        let began = Instant::now();
        let error = callback_limits(agent.post("https://discord.invalid/callback"))
            .send_json(json!({}))
            .unwrap_err();
        assert!(
            run_after_defer(Err(error), || ()).is_none(),
            "Discord was never reached, so it shows that the app did not respond"
        );
        assert!(began.elapsed() < CALLBACK_LIMIT);
    }

    #[cfg(windows)]
    #[test]
    fn an_upload_replaces_a_file_the_desktop_queued_for_the_next_start() {
        let root = std::env::temp_dir().join(format!("hub-bot-ini-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut server = named("A", "a", &root.to_string_lossy());
        server.pending_files = vec![["Game.ini".into(), "desktop".into()]];
        let engine = upload_engine(server.clone(), &root);
        engine.live()[0].state = State::Running;
        store_ini(
            &engine,
            &server,
            "Game.ini",
            "[uploaded]
",
        )
        .unwrap();
        let queued = engine.config().servers[0].pending_files.clone();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(
            queued,
            [[
                "Game.ini".to_string(),
                "[uploaded]
"
                .to_string()
            ]],
            "the later upload wins at the next start"
        );
    }

    #[cfg(windows)]
    #[test]
    fn passwords_queued_for_the_next_start_stay_out_of_the_saved_settings() {
        let root = std::env::temp_dir().join(format!("hub-bot-secret-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let server = Server {
            rcon_password: "own-admin".into(),
            server_password: "own-join".into(),
            ..named("A", "a", &root.to_string_lossy())
        };
        let engine = upload_engine(server.clone(), &root);
        engine.live()[0].state = State::Running;
        let text = "[ServerSettings]\nServerAdminPassword=queued-admin\nServerPassword=queued-join\nSpectatorPassword=queued-watch\nXPMultiplier=2\n";
        store_ini(&engine, &server, "GameUserSettings.ini", text).unwrap();
        let saved = std::fs::read_to_string(root.join("app").join("config.json")).unwrap();
        let loaded: crate::config::Config = serde_json::from_str(&saved).unwrap();
        // The game rewrites its files as it shuts down, so only the queue can bring the upload back.
        let path = loaded.servers[0].ini_dir().join("GameUserSettings.ini");
        std::fs::write(&path, "[ServerSettings]\nSpectatorPassword=game\n").unwrap();
        crate::launch::apply_ini(&loaded.servers[0], 0, 8765).unwrap();
        let started = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_dir_all(&root);
        for secret in ["queued-admin", "queued-join", "queued-watch"] {
            assert!(!saved.contains(secret), "{secret} was saved as plain text");
        }
        let value = |key| crate::ini::get(&started, "ServerSettings", key);
        assert_eq!(
            (value("ServerAdminPassword").as_deref(), value("ServerPassword").as_deref()),
            (Some("own-admin"), Some("own-join"))
        );
        assert_eq!(
            (value("SpectatorPassword").as_deref(), value("XPMultiplier").as_deref()),
            (Some("queued-watch"), Some("2"))
        );
    }

    #[test]
    fn a_running_upload_does_not_replace_the_file_when_settings_cannot_be_saved() {
        let root = std::env::temp_dir().join(format!("hub-bot-save-disabled-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut server = named("A", "a", &root.to_string_lossy());
        server.pending_files = vec![["Game.ini".into(), "[Desktop]\n".into()]];
        let engine = engine_with(server.clone());
        engine.live()[0].state = State::Running;
        let path = server.ini_dir().join("Game.ini");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"[Before]\n").unwrap();
        assert!(store_ini(&engine, &server, "Game.ini", "[Upload]\n")
            .unwrap_err()
            .contains("Saving settings is switched off"));
        assert_eq!(std::fs::read(&path).unwrap(), b"[Before]\n");
        assert_eq!(engine.config().servers[0].pending_files, server.pending_files);
        assert!(!engine.live()[0].writing_settings);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_reconnect_resumes_the_session_unless_discord_says_it_cannot() {
        let host = "gateway-us-east1-b.discord.gg";
        let expected = Some((host.to_string(), format!("wss://{host}/?v=10&encoding=json")));
        assert_eq!(resume_target(&format!("wss://{host}")), expected);
        assert_eq!(resume_target(&format!("wss://{host}/")), expected);
        for elsewhere in [
            "wss://evil.example",
            "ws://x.discord.gg",
            "wss://x.discord.gg.evil.example",
            "wss://evil.example/x.discord.gg",
            "wss://user@x.discord.gg",
            "wss://x.discord.gg:444",
            "",
        ] {
            assert_eq!(resume_target(elsewhere), None, "{elsewhere:?}");
        }
        let ended: Result<(), Box<dyn std::error::Error>> = Ok(());
        assert!(may_resume(&ended, false), "Discord asked for a reconnect");
        assert!(!may_resume(&ended, true), "Discord said the session is invalid");
        let closed = |code: u16| -> Result<(), Box<dyn std::error::Error>> { Err(Box::new(Closed(code))) };
        for code in [1005, 1001, 4000, 4001, 4002, 4003, 4005, 4008] {
            assert!(may_resume(&closed(code), false), "{code}");
        }
        for code in [4004, 4007, 4009, 4010, 4011, 4012, 4013, 4014] {
            assert!(!may_resume(&closed(code), false), "{code} ends the session");
        }
        let lost: Result<(), Box<dyn std::error::Error>> = Err("Discord stopped answering heartbeats".into());
        assert!(may_resume(&lost, false));
    }

    /// Runs one session against a stand-in gateway that sends `events` after Hello, or closes with the code of a
    /// `{ "close": code }`. Gives the host that was asked for, what the bot said first, and how the session ended.
    fn one_session(
        engine: &Arc<Engine>,
        resume: &mut Option<Resume>,
        count: &AtomicU64,
        events: Vec<Value>,
    ) -> (String, Value, Result<(), String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let gateway = thread::spawn(move || {
            let mut socket = tungstenite::accept(listener.accept().unwrap().0).unwrap();
            socket
                .send(Message::text(
                    json!({ "op": 10, "d": { "heartbeat_interval": 60_000 } }).to_string(),
                ))
                .unwrap();
            let first: Value = serde_json::from_str(socket.read().unwrap().to_text().unwrap()).unwrap();
            for event in events {
                if let Some(code) = event["close"].as_u64() {
                    let code = (code as u16).into();
                    let frame = tungstenite::protocol::CloseFrame { code, reason: "".into() };
                    socket.close(Some(frame)).unwrap();
                } else {
                    socket.send(Message::text(event.to_string())).unwrap();
                }
            }
            let _ = socket.read(); // until the bot hangs up
            first
        });
        let asked = std::cell::RefCell::new(String::new());
        let dial = |host: &str, _: &str| -> Result<Socket, Box<dyn std::error::Error>> {
            host.clone_into(&mut asked.borrow_mut());
            let stream = TcpStream::connect(address)?;
            stream.set_read_timeout(Some(Duration::from_secs(10)))?;
            Ok(
                tungstenite::client("ws://localhost/", tungstenite::stream::MaybeTlsStream::Plain(stream))
                    .map_err(|e| e.to_string())?
                    .0,
            )
        };
        let result = session("token", engine, &mut SeenInteractions::default(), resume, count, &dial).map_err(|e| e.to_string());
        let first = gateway.join().unwrap();
        (asked.into_inner(), first, result)
    }

    #[test]
    fn a_close_code_from_the_gateway_decides_whether_the_session_resumes() {
        let engine = bot_engine(vec![]);
        let (count, mut resume) = (AtomicU64::new(1), None);
        let ready = json!({ "op": 0, "s": 1, "t": "READY", "d": { "session_id": "abc", "resume_gateway_url": "wss://gateway-us-east1-b.discord.gg" } });
        // Larger than one read, and not only ASCII, as a real server list is.
        let large = json!({ "op": 0, "s": 5, "t": "GUILD_CREATE", "d": { "name": "Ærö ☃ ".repeat(200_000) } });
        let (_, _, ended) = one_session(&engine, &mut resume, &count, vec![ready.clone(), large, json!({ "close": 4000 })]);
        assert!(ended.unwrap_err().contains("(code 4000)"));
        let (_, first, ended) = one_session(&engine, &mut resume, &count, vec![ready, json!({ "close": 4004 })]);
        assert_eq!((first["op"].as_u64(), first["d"]["seq"].as_u64()), (Some(6), Some(5)));
        assert!(ended.unwrap_err().contains("rejected the bot token"));
        assert!(resume.is_none(), "a refused token is never carried on");
    }

    #[test]
    fn the_resume_loop_carries_a_session_on_until_discord_ends_it() {
        use std::sync::atomic::Ordering::SeqCst;
        let engine = bot_engine(vec![]);
        let (count, mut resume) = (AtomicU64::new(40), None);
        let ready = json!({ "op": 0, "s": 1, "t": "READY", "d": { "session_id": "abc", "resume_gateway_url": "wss://gateway-us-east1-b.discord.gg" } });
        let (host, first, ended) = one_session(
            &engine,
            &mut resume,
            &count,
            vec![
                ready.clone(),
                json!({ "op": 0, "s": 7, "t": "GUILD_CREATE", "d": {} }),
                json!({ "op": 7, "d": null }),
            ],
        );
        assert_eq!((host.as_str(), first["op"].as_u64(), ended), (GATEWAY_HOST, Some(2), Ok(())));
        assert_eq!(
            count.load(SeqCst),
            41,
            "the session goes on, so a command it received may still act"
        );
        // Discord's routine reconnect: the same session, from the last event it sent, on the host it named.
        let (host, first, ended) = one_session(
            &engine,
            &mut resume,
            &count,
            vec![json!({ "op": 0, "s": 8, "t": "RESUMED", "d": {} }), json!({ "op": 7, "d": null })],
        );
        assert_eq!(
            (host.as_str(), &first),
            (
                "gateway-us-east1-b.discord.gg",
                &json!({ "op": 6, "d": { "token": "token", "session_id": "abc", "seq": 7 } })
            )
        );
        assert_eq!((ended, count.load(SeqCst)), (Ok(()), 41));
        // Discord no longer holds it: its commands are over, and the next connection starts afresh.
        let (_, first, ended) = one_session(&engine, &mut resume, &count, vec![json!({ "op": 9, "d": false })]);
        assert_eq!(first["d"]["seq"], json!(8));
        assert!(ended.unwrap_err().contains("isn't valid") && resume.is_none());
        assert_eq!(count.load(SeqCst), 42, "a command of the ended session does nothing");
        let (host, first, _) = one_session(&engine, &mut resume, &count, vec![ready, json!({ "op": 7, "d": null })]);
        assert_eq!(
            (host.as_str(), first["op"].as_u64(), count.load(SeqCst)),
            (GATEWAY_HOST, Some(2), 43)
        );
        // Switched off while it waits to reconnect: the session ends then, and isn't there when it's on again.
        assert!(resume.is_some());
        engine.config().bot_enabled = false;
        assert_eq!(token_in_use(&engine, &mut resume, &count), None);
        assert!(resume.is_none(), "kept, its commands would run once the bot is on again");
        assert_eq!(count.load(SeqCst), 44);
        assert_eq!((token_in_use(&engine, &mut resume, &count), count.load(SeqCst)), (None, 44));
        engine.config().bot_enabled = true;
        assert_eq!(token_in_use(&engine, &mut resume, &count).as_deref(), Some("token"));
    }

    #[test]
    fn an_invalid_session_counts_as_a_failure_but_a_reconnect_does_not() {
        assert_eq!(gateway_step(&json!(7)), Step::Reconnect);
        assert_eq!(gateway_step(&json!(9)), Step::Fail);
        for op in [0, 1, 10, 11] {
            assert_eq!(gateway_step(&json!(op)), Step::Carry);
        }
        assert_eq!(gateway_step(&Value::Null), Step::Carry);
    }

    #[test]
    fn channels_follow_discords_order_and_loose_ones_go_last() {
        let channels = [
            json!({ "id": "1", "type": 4, "name": "Staff", "position": 2 }),
            json!({ "id": "2", "type": 4, "name": "Public", "position": 1 }),
            json!({ "id": "3", "type": 0, "name": "logs", "parent_id": "1", "position": 0 }),
            json!({ "id": "4", "type": 0, "name": "chat", "parent_id": "2", "position": 1 }),
            json!({ "id": "5", "type": 5, "name": "news", "parent_id": "2", "position": 0 }),
            json!({ "id": "6", "type": 0, "name": "loose", "position": 0 }),
            json!({ "id": "7", "type": 2, "name": "voice", "parent_id": "2", "position": 2 }),
        ];
        let labels: Vec<String> = channel_choices(&channels).into_iter().map(|(_, label)| label).collect();
        assert_eq!(labels, ["Public / #news", "Public / #chat", "Staff / #logs", "#loose"]);
    }

    #[test]
    fn retry_waits_double_up_to_five_minutes() {
        let secs: Vec<u64> = (1..=8).map(|n| retry_delay(n).as_secs()).collect();
        assert_eq!(secs, [5, 10, 20, 40, 80, 160, 300, 300]);
        assert_eq!(retry_delay(0).as_secs(), 5);
        assert_eq!(retry_delay(u32::MAX).as_secs(), 300);
    }

    #[test]
    fn only_the_hopeless_close_codes_stop_retrying() {
        for code in [4004, 4010, 4011, 4012, 4013, 4014] {
            assert!(fatal_reason(code).is_some(), "{code}");
        }
        for code in [1000, 1005, 4000, 4003, 4007, 4009] {
            assert!(fatal_reason(code).is_none(), "{code}");
        }
        assert!(Closed(4004).to_string().contains("token"));
    }

    #[test]
    fn a_discord_server_id_can_only_be_digits() {
        assert!(valid_guild("123456"));
        assert!(!valid_guild(""));
        assert!(!valid_guild("../users/@me"));
        assert!(load_lists("token", "1/../2").is_err());
    }

    #[test]
    fn members_show_their_server_name_and_bots_are_left_out() {
        let members = [
            json!({ "nick": "Zed", "user": { "id": "1", "username": "zed_99", "global_name": "Other" } }),
            json!({ "user": { "id": "2", "username": "amy", "global_name": "amy" } }),
            json!({ "user": { "id": "3", "username": "helper", "bot": true } }),
            json!({ "user": { "username": "no id" } }),
        ];
        assert_eq!(
            member_choices(&members),
            [("2".to_string(), "amy".to_string()), ("1".to_string(), "Zed (zed_99)".to_string())]
        );
    }

    #[test]
    fn everyone_is_left_out_of_the_roles() {
        let roles = [
            json!({ "id": "9", "name": "@everyone" }),
            json!({ "id": "2", "name": "zebra" }),
            json!({ "id": "3", "name": "Admin" }),
        ];
        let names: Vec<String> = role_choices(&roles, "9").into_iter().map(|(_, name)| name).collect();
        assert_eq!(names, ["Admin", "zebra"]);
    }

    #[test]
    fn servers_are_found_by_any_of_their_names() {
        let mut config = Config {
            servers: vec![named("Island", "PvE World", "C:/Servers/one")],
            ..Config::default()
        };
        assert_eq!(find_server(&config, None), Ok(0), "one server needs no asking");
        config.servers.push(named("Ragnarok", "PvP World", "C:/Servers/two"));
        assert!(find_server(&config, None).is_err());
        assert_eq!(find_server(&config, Some("name:ragnarok")), Ok(1));
        assert_eq!(find_server(&config, Some("name: PVE WORLD")), Ok(0));
        assert_eq!(find_server(&config, Some("name:two")), Ok(1));
        assert!(find_server(&config, Some("name:Nowhere")).unwrap_err().contains("No server"));
        config.servers.push(named("Island", "Other", "C:/Servers/three"));
        assert!(find_server(&config, Some("name:Island")).unwrap_err().contains("More than one"));
    }

    #[test]
    fn choices_narrow_as_someone_types() {
        let config = Config {
            servers: vec![named("Island", "", ""), named("Ragnarok", "", "")],
            rcon_commands: vec!["SaveWorld".into(), "DestroyWildDinos".into()],
            ..Config::default()
        };
        assert_eq!(server_choices(&config, "rag").len(), 1);
        assert_eq!(server_choices(&config, "").len(), 2);
        assert_eq!(preset_choices(&config, "save")[0]["value"], "SaveWorld");
        assert_eq!(
            preset_choices(&config, "ListPlayers")[0]["value"],
            "ListPlayers",
            "anything can be typed"
        );
        assert!(preset_choices(&Config::default(), "  ").is_empty());
        let long = "x".repeat(MAX_CHOICE_CHARS + 1);
        let config = Config {
            rcon_commands: vec![long.clone(), "Fine".into()],
            ..Config::default()
        };
        assert_eq!(preset_choices(&config, "").len(), 1, "one bad choice would void the list");
        assert!(preset_choices(&Config::default(), &long).is_empty());
    }

    #[test]
    fn raw_beats_a_preset_and_parameters_follow_it() {
        assert_eq!(rcon_text(Some("Give"), Some("1 2"), None).as_deref(), Some("Give 1 2"));
        assert_eq!(rcon_text(Some("Save"), None, None).as_deref(), Some("Save"));
        assert_eq!(rcon_text(Some("Save"), None, Some("Other")).as_deref(), Some("Other"));
        assert_eq!(rcon_text(None, Some("1"), None), None);
    }

    #[test]
    fn required_options_come_first_as_discord_insists() {
        let commands = commands(false);
        for command in commands.as_array().unwrap() {
            let options = command["options"].as_array().map_or(&[][..], Vec::as_slice);
            let first_optional = options.iter().position(|o| o["required"] != true).unwrap_or(options.len());
            assert!(
                options[first_optional..].iter().all(|o| o["required"] != true),
                "{}",
                command["name"]
            );
        }
    }

    #[test]
    fn the_status_board_shows_each_server_and_a_total() {
        let mut server = named("Island", "", "C:/Servers/one");
        server.ark_version = "96.9".into();
        server.max_players = 32;
        let hidden = Server {
            hide_from_status: true,
            ..named("Hidden", "", "")
        };
        let mut config = Config {
            servers: vec![server, hidden],
            ..Config::default()
        };
        let mut live = vec![Live::default(), Live::default()];
        live[0].state = State::Running;
        let fields = status_fields(&config, &live);
        assert_eq!(fields.len(), 2, "hidden servers stay off the board");
        assert_eq!(fields[0]["name"], "\u{1F7E2} Island v96.9");
        assert_eq!(fields[0]["value"], "Running - 0/32");
        live[0].update_available = true;
        assert_eq!(status_fields(&config, &live)[0]["value"], "Running - 0/32 (update available)");
        live[0].update_available = false;
        assert_eq!(fields[1]["value"], "Total Players Online: 0/32");
        live[0].not_responding = true;
        config.bot_folder_and_name = true;
        assert_eq!(status_fields(&config, &live)[0]["name"], "\u{1F7E3} [one] Island v96.9");
    }

    #[test]
    fn the_status_board_never_goes_over_discords_limit() {
        let servers: Vec<Server> = (0..40).map(|i| named(&format!("S{i}"), "", "")).collect();
        let live: Vec<Live> = (0..40).map(|_| Live::default()).collect();
        let config = Config {
            servers,
            ..Config::default()
        };
        assert_eq!(status_fields(&config, &live).len(), 25);
    }

    #[test]
    fn commands_only_count_from_the_chosen_server() {
        let mut config = Config::default();
        let from = |guild: &str| json!({ "guild_id": guild });
        assert!(from_my_server(&from("1"), &config).is_err(), "no server chosen yet");
        config.bot_guild = "1".into();
        assert!(from_my_server(&from("1"), &config).is_ok());
        assert!(from_my_server(&from("2"), &config).is_err());
        assert!(from_my_server(&json!({}), &config).is_err());
    }

    #[test]
    fn an_older_board_file_has_no_bot_yet() {
        let board: Board = serde_json::from_str("{\"channel\":\"1\",\"message\":\"2\"}").unwrap();
        assert_eq!((board.channel.as_str(), board.message.as_str(), board.app.as_str()), ("1", "2", ""));
    }

    #[test]
    fn multipart_carries_the_file() {
        let body = String::from_utf8(multipart("Game.ini", b"[A]")).unwrap();
        assert!(body.contains("filename=\"Game.ini\""));
        assert!(body.contains("[A]"));
        assert!(body.ends_with("--ark-server-hub-boundary--\r\n"));
    }

    #[test]
    fn granted_roles_and_users_can_use_a_command() {
        let mut config = Config::default();
        config.bot_permissions.insert(
            "status".into(),
            crate::config::BotPermission {
                roles: vec!["9".into()],
                users: vec!["5".into()],
            },
        );
        let by_role = json!({ "member": { "permissions": "0", "roles": ["9"], "user": { "id": "1" } } });
        let by_user = json!({ "member": { "permissions": "0", "roles": [], "user": { "id": "5" } } });
        let stranger = json!({ "member": { "permissions": "0", "roles": ["2"], "user": { "id": "1" } } });
        assert!(allowed(&by_role, "status", &config));
        assert!(allowed(&by_user, "status", &config));
        assert!(!allowed(&stranger, "status", &config));
        assert!(!allowed(&by_role, "kill", &config));
    }

    #[test]
    fn every_declared_command_can_be_granted_and_has_help() {
        for command in commands(true).as_array().unwrap() {
            let name = command["name"].as_str().unwrap();
            assert!(COMMANDS.contains(&name), "{name} is missing from COMMANDS");
            assert!(HELP.contains(&format!("/{name}")), "{name} is missing from the help");
        }
        assert_eq!(commands(true).as_array().unwrap().len(), COMMANDS.len());
    }

    #[test]
    fn roster_shows_names_and_ids_in_server_order() {
        assert_eq!(
            players_text("Island", "0. Bob, 0002abcd\n1. Al Ex, 00ff\n", true),
            "Players online — Island\n0: Bob (0002abcd)\n1: Al Ex (00ff)"
        );
        assert_eq!(
            players_text("Island", "No Players Connected", true),
            "Players online — Island\nThe server is empty."
        );
    }

    #[test]
    fn what_players_write_is_shown_as_typed_and_fits() {
        let roster = "0. [free](https://evil.example), 0002abcd\n1. **bold**, 00ff\n";
        let text = players_text("Island", roster, true);
        assert!(text.contains(r"0: \[free\]\(https://evil.example\) (0002abcd)"), "{text}");
        assert!(text.contains(r"1: \*\*bold\*\* (00ff)"), "{text}");
        let turned = players_text("Island", "0. \u{202e}Bob\u{2066}\u{200b}, 0002abcd\n", true);
        assert!(turned.ends_with("\n0: Bob (0002abcd)"), "{turned:?}");
        let marks: String = (0..120).map(|i| format!("{i}. {}, 000{i:05}\n", "*".repeat(40))).collect();
        let text = players_text("Island", &marks, true);
        assert!(discord_len(&text) <= MAX_REPLY_CHARS && text.contains("more"), "{text}");
        let console = |text: &str| {
            console_text(crate::rcon::Answer {
                text: text.into(),
                complete: true,
            })
        };
        assert_eq!(
            console("Bob: [x](https://evil.example)\n```"),
            "Bob: \\[x\\]\\(https://evil.example\\)\n\\`\\`\\`"
        );
        for pad in 0..2 {
            let cut = console(&format!("{}{}", "a".repeat(pad), "*".repeat(MAX_REPLY_CHARS)));
            let kept = cut.strip_suffix("\n[Display truncated]").unwrap();
            assert!(kept.ends_with("\\*") && discord_len(&cut) <= MAX_REPLY_CHARS, "{pad}");
        }
    }

    #[test]
    fn discord_changes_are_noted_by_user_and_result() {
        let engine = bot_engine(vec![named("Island", "a", "C:/a")]);
        let recent = || {
            lock(&engine.tools)
                .recent
                .front()
                .map(|event| event.text.clone())
                .unwrap_or_default()
        };
        run_command(&command("status", admin()), &engine, &this_session());
        run_command(&command("get_gus_ini", admin()), &engine, &this_session());
        assert_eq!(recent(), "", "reading changes nothing");
        run_command(&command("stop", admin()), &engine, &this_session());
        assert_eq!(recent(), "Island / Refused stop (not_done) from user 7 through Discord");
        let mut stranger = command("rcon", json!({ "permissions": "0", "roles": [], "user": { "id": "99" } }));
        stranger["data"]["options"] = json!([{ "name": "raw", "value": "SetSecret hunter2" }]);
        run_command(&stranger, &engine, &this_session());
        assert_eq!(recent(), "Island / Refused rcon (not_allowed) from user 99 through Discord");
        let odd = json!({ "guild_id": "1", "member": { "user": { "id": "5 [x](y)" } }, "data": { "name": "hunter2" } });
        run_command(&odd, &engine, &this_session());
        assert!(recent().ends_with("Refused an unknown command (not_allowed) from user without an id through Discord"));
    }

    #[test]
    fn a_long_player_list_fits_in_one_reply() {
        let reply: String = (0..120).map(|i| format!("{i}. Player Number {i}, 000{i:05}\n")).collect();
        let text = players_text("Island", &reply, true);
        assert!(text.chars().count() <= MAX_REPLY_CHARS, "{}", text.chars().count());
        assert!(text.lines().last().unwrap().starts_with("...and "));
        assert!(
            text.lines()
                .all(|l| l.starts_with("Players online") || l.starts_with("...") || l.ends_with(')')),
            "no half lines"
        );
    }

    #[test]
    fn a_roster_with_non_bmp_names_fits_discords_reply_budget() {
        let emoji = "\u{1F30D}";
        let roster = (0..10)
            .map(|index| format!("{index}. {}, {:032x}", emoji.repeat(200), index + 1))
            .collect::<Vec<_>>()
            .join("\n");
        let text = players_text(&emoji.repeat(500), &roster, true);
        assert!(discord_len(&text) <= MAX_REPLY_CHARS);
        assert!(text.contains("more"), "{text}");
    }

    #[test]
    fn a_partial_roster_is_not_reported_empty_or_complete() {
        let text = players_text("Island", "", false);
        assert!(text.contains("partial reply") && text.contains("could not be confirmed"));
        assert!(!text.contains("The server is empty"));
        let raw = console_text(crate::rcon::Answer {
            text: "answer".into(),
            complete: false,
        });
        assert!(raw.starts_with("Sent. The console reply may be incomplete.") && raw.ends_with("answer"));
        let clipped = console_text(crate::rcon::Answer {
            text: "😀".repeat(MAX_REPLY_CHARS),
            complete: true,
        });
        assert!(clipped.ends_with("[Display truncated]") && clipped.encode_utf16().count() <= MAX_REPLY_CHARS);
    }

    #[test]
    fn only_administrators_pass() {
        assert!(is_admin(&json!({ "member": { "permissions": "8" } })));
        assert!(!is_admin(&json!({ "member": { "permissions": "2048" } })));
        assert!(!is_admin(&json!({})));
    }

    #[test]
    fn security_guards_block_empty_grants_url_injection_boundary_collision_and_redirects() {
        // Empty entries in grants must never match a missing user/role id.
        let mut config = Config::default();
        config.bot_permissions.insert(
            "kill".into(),
            crate::config::BotPermission {
                roles: vec![String::new()],
                users: vec![String::new()],
            },
        );
        assert!(!allowed(
            &json!({ "member": { "permissions": "0", "roles": [""], "user": {} } }),
            "kill",
            &config
        ));

        // Snowflake and interaction token validation reject path traversal and query injection.
        assert!(callback_url(&json!({ "id": "123456", "token": "abc-123_XYZ.token" })).is_some());
        for bad in [
            json!({ "id": "../users/@me", "token": "tok" }),
            json!({ "id": "123", "token": "../../guilds/1" }),
            json!({ "id": "123", "token": "tok?x=1" }),
            json!({ "id": "123", "token": ".." }),
        ] {
            assert!(callback_url(&bad).is_none(), "{bad}");
        }
        assert!(original_url(&json!({ "application_id": "123", "token": "valid_tok" })).is_some());
        assert!(original_url(&json!({ "application_id": "../1", "token": "valid_tok" })).is_none());
        assert!(original_url(&json!({ "application_id": "123", "token": "bad/tok" })).is_none());

        // resume_target rejects empty labels, leading dots, backslashes and whitespace.
        for bad in [
            "wss://.discord.gg",
            "wss://a..discord.gg",
            "wss://-bad.discord.gg",
            "wss://bad\\.discord.gg",
            "wss://bad host.discord.gg",
        ] {
            assert!(resume_target(bad).is_none(), "{bad}");
        }

        // Multipart picks a fresh boundary when file bytes contain the default boundary.
        let colliding = format!("[ServerSettings]\r\n--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"content\"\r\n\r\n@everyone");
        let (boundary, body) = multipart_body(&json!({ "attachments": [] }), "Game.ini", colliding.as_bytes());
        assert_ne!(boundary, BOUNDARY);
        let body_text = String::from_utf8(body).unwrap();
        assert!(body_text.starts_with(&format!("--{boundary}\r\n")));
        assert!(body_text.ends_with(&format!("\r\n--{boundary}--\r\n")));

        // Status board sums max_players in u64 without overflowing u32.
        let big = Server {
            max_players: u32::MAX,
            ..named("Big", "", "")
        };
        let fields = status_fields(
            &Config {
                servers: vec![big.clone(), big],
                ..Config::default()
            },
            &[Live::default(), Live::default()],
        );
        let total = fields.last().unwrap()["value"].as_str().unwrap();
        assert!(total.contains(&format!("0/{}", u64::from(u32::MAX) * 2)), "{total}");

        // fetch_ini refuses HTTP redirects instead of following them.
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/Game.ini", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0u8; 4096]);
            let _ = write!(
                stream,
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        });
        let fetched = fetch_ini_with(&mock_http(), &url, "Game.ini");
        server.join().unwrap();
        assert!(fetched.unwrap_err().contains("redirected"));
    }
}
