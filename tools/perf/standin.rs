//! A cheap stand-in for ArkAscendedServer.exe, so the Hub supervises real processes without ASA.
//! Std only: build with `rustc -O --edition 2021 tools/perf/standin.rs -o <install>/ShooterGame/Binaries/Win64/ArkAscendedServer.exe`.
//!
//! - Writes ShooterGame/Saved/Logs/ShooterGame.log beside its install: the startup lines, then one line every
//!   10 seconds (the rate of an idle server's log).
//! - Answers Source RCON on the port named by `RCONPort=` in its arguments or GameUserSettings.ini (any password).
//!   ListPlayers lists the players joined so far; SaveWorld and DoExit answer as ASA does.
//! - Harness commands over RCON: `perfjoin <n>` and `perfleave <n>` write a join or leave line for player n
//!   to the log at once; `perfcrash` ends the process abnormally (abort), as a crash would.
//! - `standin --self-test` checks its own protocol code and exits.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const AUTH: i32 = 3;
const AUTH_RESPONSE: i32 = 2;
const EXEC: i32 = 2;
const RESPONSE: i32 = 0;

struct Game {
    log: Mutex<File>,
    players: Mutex<BTreeSet<u32>>,
}

impl Game {
    fn line(&self, text: &str) {
        let mut log = self.log.lock().unwrap();
        let _ = writeln!(log, "[{}] {}: {text}", stamp(), stamp());
        let _ = log.flush();
    }

    fn answer(&self, command: &str) -> Option<String> {
        let mut words = command.split_whitespace();
        let verb = words.next().unwrap_or("").to_ascii_lowercase();
        let player: u32 = words.next().and_then(|n| n.parse().ok()).unwrap_or(0);
        Some(match verb.as_str() {
            "listplayers" => {
                let players = self.players.lock().unwrap();
                if players.is_empty() {
                    "No Players Connected".into()
                } else {
                    players.iter().enumerate().map(|(i, n)| format!("{i}. Perf{n}, {}\n", id(*n))).collect()
                }
            }
            "saveworld" => {
                self.line("World Saved");
                "World Saved".into()
            }
            "doexit" => {
                self.line("Closing by request");
                return None;
            }
            "perfjoin" => {
                self.players.lock().unwrap().insert(player);
                self.line(&format!("Perf{player} [UniqueNetId:{} Platform:PC] joined this ARK!", id(player)));
                "joined".into()
            }
            "perfleave" => {
                self.players.lock().unwrap().remove(&player);
                self.line(&format!("Perf{player} [UniqueNetId:{} Platform:PC] left this ARK!", id(player)));
                "left".into()
            }
            "perfcrash" => std::process::abort(),
            _ => "Server received, But no response!! ".into(),
        })
    }
}

fn id(player: u32) -> String {
    format!("0002{player:028x}")
}

fn stamp() -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    format!("{}.{:03}", now.as_secs(), now.subsec_millis())
}

fn packet(id: i32, kind: i32, body: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 14);
    out.extend_from_slice(&(body.len() as i32 + 10).to_le_bytes());
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(body.as_bytes());
    out.extend_from_slice(&[0, 0]);
    out
}

fn read_packet(stream: &mut impl Read) -> io::Result<(i32, i32, String)> {
    let mut head = [0; 4];
    stream.read_exact(&mut head)?;
    let size = i32::from_le_bytes(head);
    if !(10..=1 << 20).contains(&size) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad packet size"));
    }
    let mut rest = vec![0; size as usize];
    stream.read_exact(&mut rest)?;
    let id = i32::from_le_bytes(rest[0..4].try_into().unwrap());
    let kind = i32::from_le_bytes(rest[4..8].try_into().unwrap());
    let body = String::from_utf8_lossy(&rest[8..rest.len() - 2]).into_owned();
    Ok((id, kind, body))
}

fn serve(game: Arc<Game>, mut stream: TcpStream) -> io::Result<()> {
    loop {
        let (id, kind, body) = read_packet(&mut stream)?;
        match kind {
            AUTH => stream.write_all(&packet(id, AUTH_RESPONSE, ""))?,
            EXEC => match game.answer(&body) {
                Some(text) => stream.write_all(&packet(id, RESPONSE, &text))?,
                None => {
                    stream.write_all(&packet(id, RESPONSE, "Exiting..."))?;
                    thread::sleep(Duration::from_millis(200));
                    std::process::exit(0);
                }
            },
            _ => {}
        }
    }
}

/// `RCONPort=` from the command line, else from the install's GameUserSettings.ini, as ASA reads it.
fn rcon_port(shooter: &std::path::Path) -> Option<u16> {
    let ini = fs::read_to_string(shooter.join("Saved/Config/WindowsServer/GameUserSettings.ini")).unwrap_or_default();
    std::env::args().skip(1).chain(ini.lines().map(str::to_owned)).find_map(|arg| {
        let at = arg.find("RCONPort=")? + "RCONPort=".len();
        arg[at..].chars().take_while(char::is_ascii_digit).collect::<String>().parse().ok()
    })
}

fn self_test() {
    let wire = packet(7, EXEC, "ListPlayers");
    assert_eq!(read_packet(&mut wire.as_slice()).unwrap(), (7, EXEC, "ListPlayers".into()));
    assert_eq!(id(1).len(), 32);
    println!("standin self-test ok");
}

fn main() -> io::Result<()> {
    if std::env::args().nth(1).as_deref() == Some("--self-test") {
        self_test();
        return Ok(());
    }
    let exe = std::env::current_exe()?;
    // <install>/ShooterGame/Binaries/Win64/ArkAscendedServer.exe -> <install>/ShooterGame/Saved/Logs
    let shooter: PathBuf = exe.ancestors().nth(3).expect("an install layout").to_path_buf();
    let port = rcon_port(&shooter).unwrap_or(27020);
    let logs = shooter.join("Saved").join("Logs");
    fs::create_dir_all(&logs)?;
    let log = OpenOptions::new().create(true).write(true).truncate(true).open(logs.join("ShooterGame.log"))?;
    let game = Arc::new(Game {
        log: Mutex::new(log),
        players: Mutex::new(BTreeSet::new()),
    });
    game.line("Log file open, perf stand-in");
    game.line("ARK Version: perf stand-in");
    let listener = TcpListener::bind(("0.0.0.0", port))?;
    game.line("Server has completed startup and is now advertising for join.");
    let ticker = Arc::clone(&game);
    thread::spawn(move || loop {
        thread::sleep(Duration::from_secs(10));
        ticker.line("LogStandIn: tick");
    });
    for stream in listener.incoming().flatten() {
        let game = Arc::clone(&game);
        thread::spawn(move || serve(game, stream));
    }
    Ok(())
}
