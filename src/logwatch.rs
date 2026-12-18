//! Turns server log lines and RCON replies into events.

use std::io::{BufRead, Read};

/// The most of one log line `replay` holds at a time.
const MAX_LINE: u64 = 1 << 20;

#[derive(Debug, PartialEq)]
pub enum Event {
    Starting,
    Ready,
    ShuttingDown,
    Joined(Player),
    Left(Player),
    AdminCommand(String),
    Chat(String),
}

/// What each kind of log event is called, in the order of `Event::slot`.
pub const EVENT_NAMES: [&str; 7] = [
    "Server starting",
    "Server ready",
    "Server shutting down",
    "Player joined",
    "Player left",
    "Admin command",
    "Chat message",
];

impl Event {
    pub fn slot(&self) -> usize {
        match self {
            Event::Starting => 0,
            Event::Ready => 1,
            Event::ShuttingDown => 2,
            Event::Joined(_) => 3,
            Event::Left(_) => 4,
            Event::AdminCommand(_) => 5,
            Event::Chat(_) => 6,
        }
    }
}

pub fn parse(line: &str) -> Option<Event> {
    // Player chat comes first: players can type anything, including the lines below.
    if let Some((account, _, message)) = sender_chat(line) {
        Some(Event::Chat(format!("{account}: {message}")))
    } else if line.split_once(": ").is_some_and(|(_, text)| text.starts_with("SERVER:")) {
        // A line that opens with the server's name is an announcement, even one quoting a join record.
        line.split_once("SERVER:")
            .map(|(_, message)| Event::Chat(format!("SERVER: {}", message.trim())))
    } else if let Some(membership) = membership_in(line) {
        // Before the other server chat and lifecycle lines: a player may be named like one, and that must stay a join.
        membership
    } else if let Some((_, message)) = line.split_once("SERVER:") {
        Some(Event::Chat(format!("SERVER: {}", message.trim())))
    } else if let Some((_, rest)) = line.split_once("AdminCmd:") {
        // Before the lifecycle lines: a broadcast can quote any of them.
        Some(Event::AdminCommand(rest.trim().to_string()))
    } else if line.contains("Server has completed startup and is now advertising for join") {
        Some(Event::Ready)
    } else if line.contains("Closing by request") {
        Some(Event::ShuttingDown)
    } else if line.contains("Log file open,") || line.contains("ARK Version:") {
        Some(Event::Starting)
    } else {
        None
    }
}

/// A join or leave record, which ends with the message and carries the player's ID. The outer
/// `None` means the line isn't one; the inner is `None` when the player can't be read from it.
fn membership_in(line: &str) -> Option<Option<Event>> {
    let line = line.trim_end();
    if !line.contains(" [UniqueNetId:") {
        return None;
    }
    if line.ends_with("joined this ARK!") {
        Some(player_in(line).map(Event::Joined))
    } else if line.ends_with("left this ARK!") {
        Some(player_in(line).map(Event::Left))
    } else {
        None
    }
}

/// A player's chat line, `date: Account (Survivor): message`. A server line or an admin command with
/// "): " in it isn't a player. A player whose account name starts like one is told by `chat_among`.
fn sender_chat(line: &str) -> Option<(&str, &str, &str)> {
    player_chat(line).filter(|(account, ..)| !account.starts_with("SERVER:") && !account.starts_with("AdminCmd:"))
}

/// The account name, in-game name and message from a player's chat line.
fn player_chat(line: &str) -> Option<(&str, &str, &str)> {
    let after_date = line.get(line.find('_')?..)?;
    let text = after_date.split_once(':')?.1.trim_start();
    let (head, message) = text.split_once("): ")?;
    let open = head.rfind('(').filter(|i| *i > 0)?;
    Some((head[..open].trim(), head[open + 1..].trim(), message.trim()))
}

/// Who sent a chat line and its `text` (as `parse` gave it), with the `players` on now. An
/// announcement with "(…): " in it looks just like a player named "SERVER: …" talking, so only an
/// account that is really on counts as one, and is then shown after its in-game name.
pub fn chat_among<'a>(line: &'a str, text: String, players: &[Player]) -> (Option<(&'a str, &'a str)>, String) {
    match player_chat(line).filter(|(account, ..)| account.starts_with("SERVER:") && players.iter().any(|p| p.name == *account)) {
        Some((account, profile, message)) => (Some((account, profile)), format!("{profile} ({account}): {message}")),
        None => (chat_sender(line), text),
    }
}

/// Who sent a chat line, as account and in-game name. Chat is the only place the log gives both.
fn chat_sender(line: &str) -> Option<(&str, &str)> {
    sender_chat(line).map(|(account, profile, _)| (account, profile))
}

/// What a log says happened, for reconnecting to a running server: whether it finished starting,
/// who is on now, how many bytes it holds, and whether it's shutting down. One line at a time, as
/// logs can be large. A read error is noted in the app log with the file's path.
pub fn replay_file(path: &std::path::Path, log: impl std::io::BufRead) -> (bool, Vec<Player>, u64, bool) {
    replay_logged(log, Some(path))
}

#[cfg(test)]
fn replay(log: impl std::io::BufRead) -> (bool, Vec<Player>, u64, bool) {
    replay_logged(log, None)
}

fn replay_logged(mut log: impl std::io::BufRead, path: Option<&std::path::Path>) -> (bool, Vec<Player>, u64, bool) {
    let mut ready = false;
    let mut closing = false;
    let mut online: Vec<Player> = Vec::new();
    let mut length = 0;
    let mut bytes = Vec::new();
    let mut oversized = false;
    loop {
        bytes.clear();
        // A log with no line breaks must not be read into memory whole; the rest comes as the next piece.
        match (&mut log).take(MAX_LINE).read_until(b'\n', &mut bytes) {
            Ok(0) => break,
            Err(error) => {
                let place = path.map_or_else(|| "a server log".to_string(), |p| p.display().to_string());
                crate::engine::write_app_log(
                    "app",
                    &format!("Reading {place} stopped after {length} bytes, so what it says about the server may be incomplete: {error}"),
                );
                break;
            }
            Ok(read) if bytes.ends_with(b"\n") => {
                length += read as u64;
                if std::mem::take(&mut oversized) {
                    continue;
                }
            }
            // Skip oversized records without holding them in memory or parsing their suffix.
            Ok(read) if read as u64 == MAX_LINE || oversized => {
                length += read as u64;
                oversized = true;
                continue;
            }
            // Leave a partial final record for the tailer to read again with the next append.
            Ok(_) => break,
        }
        match parse(String::from_utf8_lossy(&bytes).trim_end_matches(['\r', '\n'])) {
            Some(Event::Ready) => {
                ready = true;
                closing = false;
            }
            Some(Event::Starting) => {
                // A new session: what the last one reported no longer holds.
                ready = false;
                closing = false;
                online.clear();
            }
            Some(Event::ShuttingDown) => closing = true,
            Some(Event::Joined(player)) if !online.iter().any(|p| p.id == player.id) => online.push(player),
            Some(Event::Left(player)) => online.retain(|p| p.id != player.id),
            _ => {}
        }
    }
    (ready, online, length, closing)
}

/// The console's player list has no in-game names, so the ones already learned carry over.
pub fn keep_profiles(mut fresh: Vec<Player>, known: &[Player]) -> Vec<Player> {
    for player in &mut fresh {
        if let Some(same) = known.iter().find(|k| k.id == player.id) {
            player.profile.clone_from(&same.profile);
        }
    }
    fresh
}

/// IDs go into console commands, so anything but plain letters and digits is refused.
fn clean_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric())
}

/// Name and ID from `date: Name [UniqueNetId:id Platform:x] joined this ARK!`.
fn player_in(line: &str) -> Option<Player> {
    let (head, rest) = line.split_once(" [UniqueNetId:")?;
    let name = head.split_once(": ")?.1.trim().to_string();
    let id = rest.split_once(" Platform:")?.0.trim().to_string();
    clean_id(&id).then_some(Player {
        name,
        id,
        profile: String::new(),
    })
}

#[derive(Clone, Debug, PartialEq)]
pub struct Player {
    pub name: String,
    pub id: String,
    /// The in-game name, once the player has said something in chat.
    pub profile: String,
}

/// Parses the `ListPlayers` reply, lines shaped like `0. Name, 0002abcd`.
pub fn players(reply: &str) -> Vec<Player> {
    reply
        .lines()
        .filter_map(|line| {
            let (index, rest) = line.trim().split_once(". ")?;
            index.parse::<u32>().ok()?;
            let (name, id) = rest.rsplit_once(',')?;
            clean_id(id.trim()).then(|| Player {
                name: name.trim().to_string(),
                id: id.trim().to_string(),
                profile: String::new(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn players_cannot_forge_events_or_ids_from_chat() {
        let chat = "2026.11.04_10.15.00: Bob (Rex): Closing by request";
        assert_eq!(parse(chat), Some(Event::Chat("Bob: Closing by request".into())));
        let forged = "2026.11.04_10.15.00: x [UniqueNetId:abc|DoExit Platform:y] joined this ARK!";
        assert_eq!(parse(forged), None);
        let real = "2026.11.04_10.15.00: Bob (x) [UniqueNetId:00ab Platform:PC] joined this ARK!";
        assert!(matches!(parse(real), Some(Event::Joined(p)) if p.id == "00ab" && p.name == "Bob (x)"));
    }

    #[test]
    fn a_player_named_like_a_lifecycle_line_is_still_a_join_or_leave() {
        for name in ["Closing by request", "Log file open,", "ARK Version: 1"] {
            let join = format!("2026.11.04_10.15.00: {name} [UniqueNetId:00ab Platform:PC] joined this ARK!");
            assert!(
                matches!(parse(&join), Some(Event::Joined(p)) if p.name == name && p.id == "00ab"),
                "{name}"
            );
            let left = format!("2026.11.04_10.16.00: {name} [UniqueNetId:00ab Platform:PC] left this ARK!");
            assert!(matches!(parse(&left), Some(Event::Left(p)) if p.name == name), "{name}");
        }
        let (_, online, _, closing) = replay(
            "Log file open,
2026.11.04_10.15.00: Closing by request [UniqueNetId:00ab Platform:PC] joined this ARK!
"
            .as_bytes(),
        );
        assert!(!closing);
        assert_eq!(online.len(), 1);
    }

    #[test]
    fn recognises_lifecycle_lines() {
        assert_eq!(
            parse("x Server has completed startup and is now advertising for join."),
            Some(Event::Ready)
        );
        assert_eq!(parse("Closing by request"), Some(Event::ShuttingDown));
        assert_eq!(parse("nothing here"), None);
    }

    #[test]
    fn reads_join_names() {
        let line = "2026.11.04_10.15.00: Rex: The King [UniqueNetId:0002 Platform:None] joined this ARK!";
        let rex = Player {
            name: "Rex: The King".into(),
            id: "0002".into(),
            profile: String::new(),
        };
        assert_eq!(parse(line), Some(Event::Joined(rex)));
    }

    #[test]
    fn a_log_replay_recovers_state_and_players() {
        let join = |name: &str, id: &str| format!("2026.11.04_10.15.00: {name} [UniqueNetId:{id} Platform:None] joined this ARK!");
        let left = "2026.11.04_10.16.00: Ann [UniqueNetId:0003 Platform:None] left this ARK!";
        let log = format!(
            "Log file open,\nServer has completed startup and is now advertising for join.\n{}\n{}\n{left}\n",
            join("Rex", "0002"),
            join("Ann", "0003")
        );
        let (ready, online, length, closing) = replay(log.as_bytes());
        assert!(!closing);
        assert!(ready);
        assert_eq!(length, log.len() as u64);
        assert_eq!(online.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["Rex"]);
        assert!(!replay("Log file open,\n".as_bytes()).0, "still starting");
        assert!(replay("x Closing by request\n".as_bytes()).3, "shutting down");
        assert!(
            !replay("x Closing by request\nLog file open,\n".as_bytes()).3,
            "started again since"
        );
    }

    #[test]
    fn in_game_names_come_from_chat_and_survive_a_refresh() {
        assert_eq!(chat_sender("2026.11.04_10.15.00: Rex (Bob): hello"), Some(("Rex", "Bob")));
        assert_eq!(chat_sender("2026.11.04_10.15.00: SERVER: Saving (world): now"), None);
        // A player saying "SERVER:" is still a player, and gives both names.
        assert_eq!(
            chat_sender("2026.11.04_10.15.00: Rex (Bob): SERVER: free dinos"),
            Some(("Rex", "Bob"))
        );
        let known = [Player {
            name: "Rex".into(),
            id: "0002".into(),
            profile: "Bob".into(),
        }];
        let fresh = keep_profiles(players("0. Rex, 0002\n1. Ann, 0003"), &known);
        assert_eq!(fresh[0].profile, "Bob");
        assert_eq!(fresh[1].profile, "");
    }

    #[test]
    fn reads_chat() {
        assert_eq!(
            parse("2026.11.04_10.15.00: Rex (Bob): hello"),
            Some(Event::Chat("Rex: hello".into()))
        );
        assert_eq!(parse("x SERVER: Saving"), Some(Event::Chat("SERVER: Saving".into())));
        assert_eq!(
            parse("2026.11.04_10.15.00: Rex (Bob): SERVER: free dinos"),
            Some(Event::Chat("Rex: SERVER: free dinos".into()))
        );
        assert_eq!(
            parse("2026.11.04_10.15.00: SERVER: back soon (maybe): sorry"),
            Some(Event::Chat("SERVER: back soon (maybe): sorry".into()))
        );
    }

    #[test]
    fn a_join_with_the_server_token_in_the_name_is_not_chat() {
        let join = "2026.11.04_10.15.00: Bob SERVER: Two [UniqueNetId:00ab Platform:PC] joined this ARK!";
        assert!(matches!(parse(join), Some(Event::Joined(p)) if p.name == "Bob SERVER: Two" && p.id == "00ab"));
    }

    #[test]
    fn an_announcement_quoting_a_join_or_a_version_is_not_one() {
        let quoted = "2026.11.04_10.15.00: SERVER: Bob [UniqueNetId:00ab Platform:PC] joined this ARK!";
        assert!(matches!(parse(quoted), Some(Event::Chat(_))));
        let broadcast = "2026.11.04_10.15.00: AdminCmd: Broadcast ARK Version: 9";
        assert_eq!(parse(broadcast), Some(Event::AdminCommand("Broadcast ARK Version: 9".into())));
        let log = format!("Log file open,\nServer has completed startup and is now advertising for join.\n{broadcast}\n{quoted}\n");
        let (ready, online, _, _) = replay(log.as_bytes());
        assert!(ready && online.is_empty());
    }

    #[test]
    fn a_new_startup_clears_the_last_sessions_readiness_and_players() {
        let log = "Log file open,
Server has completed startup and is now advertising for join.
2026.11.04_10.15.00: Rex [UniqueNetId:0002 Platform:None] joined this ARK!
Log file open,
";
        let (ready, online, _, closing) = replay(log.as_bytes());
        assert!(!ready && online.is_empty() && !closing);
    }

    #[test]
    fn reads_player_list() {
        let list = players("0. Rex, 0002abc\n1. Ann, Lee, 0002def\n\nNo Players Connected");
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].name, "Ann, Lee");
        assert_eq!(list[1].id, "0002def");
    }

    #[test]
    fn replay_counts_a_log_with_no_line_breaks_without_holding_it() {
        let size = 3 * MAX_LINE as usize + 5;
        let log = vec![b'x'; size];
        let (ready, online, length, closing) = replay(std::io::Cursor::new(log));
        assert_eq!((ready, online.len(), length, closing), (false, 0, size as u64, false));
    }

    #[test]
    fn replay_leaves_a_split_join_for_the_next_read() {
        let first = "Log file open,\r\n";
        let join = "2026.11.04_10.15.00: Rex [UniqueNetId:0002 Platform:None] joined this ARK!";
        let partial = format!("{first}{}\r", join);
        let (_, online, cursor, _) = replay(partial.as_bytes());
        assert!(online.is_empty());
        assert_eq!(cursor as usize, first.len());
        let whole = format!("{partial}\n");
        let (_, online, end, _) = replay(&whole.as_bytes()[cursor as usize..]);
        assert_eq!(online[0].id, "0002");
        assert_eq!((cursor + end) as usize, whole.len());
    }

    #[test]
    fn an_admin_command_with_brackets_in_it_is_not_chat() {
        let admin = "2026.11.04_10.15.00: AdminCmd: ServerChat hello (all): now (PlayerName: Rex)";
        assert_eq!(
            parse(admin),
            Some(Event::AdminCommand("ServerChat hello (all): now (PlayerName: Rex)".into()))
        );
        assert_eq!(chat_sender(admin), None);
        // Known limit: a join by a name shaped like chat can't be told from a player typing a join
        // record into chat, which must never add one to the roster, so it stays chat.
        let join = "2026.11.04_10.15.00: Bob (x): hi [UniqueNetId:00ab Platform:PC] joined this ARK!";
        assert!(matches!(parse(join), Some(Event::Chat(_))));
    }
}
