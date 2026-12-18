//! Minimal Source RCON client, the protocol ASA servers speak.
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

const AUTH: i32 = 3;
const AUTH_RESPONSE: i32 = 2;
const EXEC: i32 = 2;
const CLIENT_ID: i32 = 195_936_478;
const TIMEOUT: Duration = Duration::from_millis(20_000);
pub(crate) const LOGIN_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PACKET: usize = 1 << 20;
/// Some servers split answers into packets of 4096 bytes, so a body this long may have more after it. ASA sends a
/// longer one whole, in one packet, so a body past `SPLIT_MOST` is the end.
const SPLIT_AT: usize = 4000;
const SPLIT_MOST: usize = 4096;
const MORE_WAIT: Duration = Duration::from_millis(400);
const AUTH_PACKETS: usize = 8;
/// A server that never stops sending full packets can't grow an answer past this.
const MAX_ANSWER: usize = 4 << 20;
/// Late pieces of earlier answers skipped before giving up on a kept connection.
const MAX_STALE: usize = 64;

/// What a command answered, and whether that is known to be all of it. An answer isn't whole when
/// it filled the packets and then went quiet, hit the size cap, or ran past the time allowed: the end is unconfirmed.
#[derive(Debug)]
pub struct Answer {
    pub text: String,
    pub complete: bool,
}

pub struct Rcon {
    stream: TcpStream,
    /// The id of the last command sent. Each command has its own, from CLIENT_ID + 1.
    last: i32,
    /// Set when a read stopped partway through a packet, so where the next one starts is lost.
    broken: bool,
}

/// Live commands accept a single alphanumeric player token. Ban files require a full EOS ID.
pub(crate) fn safe_player_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

pub(crate) fn packet(id: i32, kind: i32, body: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 14);
    out.extend_from_slice(&((body.len() + 10) as i32).to_le_bytes());
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(body.as_bytes());
    out.extend_from_slice(&[0, 0]);
    out
}

#[cfg(test)]
pub(crate) fn read_packet(stream: &mut impl Read) -> io::Result<(i32, i32, String)> {
    let mut size = [0; 4];
    stream.read_exact(&mut size)?;
    let size = u32::from_le_bytes(size) as usize;
    if !(10..=MAX_PACKET).contains(&size) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; size];
    stream.read_exact(&mut bytes)?;
    let id = i32::from_le_bytes(bytes[..4].try_into().unwrap());
    let kind = i32::from_le_bytes(bytes[4..8].try_into().unwrap());
    let body = String::from_utf8(bytes[8..size - 2].to_vec()).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    Ok((id, kind, body))
}

fn time_left(deadline: Instant) -> io::Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        Err(io::ErrorKind::TimedOut.into())
    } else {
        Ok(left)
    }
}

fn validate_body(body: &str, what: &str) -> io::Result<()> {
    if body.as_bytes().contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("The RCON {what} contains a NUL byte"),
        ));
    }
    if body.len() > MAX_PACKET - 10 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("The RCON {what} exceeds the maximum packet size"),
        ));
    }
    Ok(())
}

fn validate_command(command: &str) -> io::Result<()> {
    validate_body(command, "command")?;
    if command.chars().any(char::is_control) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "The RCON command contains a line break or control character",
        ));
    }
    Ok(())
}

impl Rcon {
    pub fn connect(addr: SocketAddr, password: &str) -> io::Result<Self> {
        Self::connect_before(addr, password, Instant::now() + LOGIN_TIMEOUT)
    }

    pub(crate) fn connect_before(addr: SocketAddr, password: &str, deadline: Instant) -> io::Result<Self> {
        validate_body(password, "password")?;
        let stream = TcpStream::connect_timeout(&addr, time_left(deadline)?)?;
        let mut rcon = Self {
            stream,
            last: CLIENT_ID,
            broken: false,
        };
        rcon.write_before(&packet(CLIENT_ID, AUTH, password), deadline)?;
        // The server may send an empty reply first; a few packets are allowed, not a stream of them.
        for _ in 0..AUTH_PACKETS {
            let (id, kind, _) = rcon.read_until(deadline, LOGIN_TIMEOUT)?;
            if kind == AUTH_RESPONSE {
                if id == -1 {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "Authentication failed. Check the RCON password and server/port.",
                    ));
                }
                if id == CLIENT_ID {
                    return Ok(rcon);
                }
            }
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "The server never answered the RCON login",
        ))
    }

    /// None once the server has closed this connection, else whether something is waiting to be read.
    fn waiting(&self) -> Option<bool> {
        self.stream.set_nonblocking(true).ok()?;
        let seen = loop {
            match self.stream.peek(&mut [0u8]) {
                Ok(0) => break None,
                Ok(_) => break Some(true),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => break (e.kind() == io::ErrorKind::WouldBlock).then_some(false),
            }
        };
        self.stream.set_nonblocking(false).ok()?;
        seen
    }

    /// False once the server has closed this connection (it stopped or restarted), or once a
    /// packet was cut short so what comes next can't be told apart.
    pub fn is_open(&self) -> bool {
        !self.broken && self.waiting().is_some()
    }

    pub fn command(&mut self, command: &str) -> io::Result<String> {
        self.command_before(command, Instant::now() + TIMEOUT)
    }

    pub(crate) fn command_before(&mut self, command: &str, deadline: Instant) -> io::Result<String> {
        let id = self.send_before(command, deadline)?;
        self.answer_before(id, deadline).map(|answer| answer.text)
    }

    /// As `command`, with an error also saying whether the command had gone out (after that, a
    /// timeout can mean it is still running), and whether the answer is known to be whole.
    pub fn run_checked(&mut self, command: &str) -> Result<Answer, (bool, io::Error)> {
        self.run_checked_before(command, Instant::now() + TIMEOUT)
    }

    pub(crate) fn run_checked_before(&mut self, command: &str, deadline: Instant) -> Result<Answer, (bool, io::Error)> {
        let id = self.send_before(command, deadline).map_err(|e| (false, e))?;
        self.answer_before(id, deadline).map_err(|e| (true, e))
    }

    #[cfg(test)]
    fn send(&mut self, command: &str) -> io::Result<i32> {
        self.send_before(command, Instant::now() + TIMEOUT)
    }

    /// Drains stale frames and writes the command within the command's overall deadline.
    fn send_before(&mut self, command: &str, deadline: Instant) -> io::Result<i32> {
        if self.broken {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "The RCON connection lost its place in the stream",
            ));
        }
        validate_command(command)?;
        // Drop queued packets so they can't be mistaken for replies to the next command.
        for _ in 0..MAX_STALE {
            match self.waiting() {
                Some(true) => {
                    self.read_until(deadline, TIMEOUT)?;
                }
                Some(false) => break,
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "The RCON connection was closed by the server",
                    ));
                }
            }
        }
        self.last = if self.last == i32::MAX { CLIENT_ID + 1 } else { self.last + 1 };
        let id = self.last;
        self.write_before(&packet(id, EXEC, command), deadline)?;
        Ok(id)
    }

    fn write_before(&mut self, mut bytes: &[u8], deadline: Instant) -> io::Result<()> {
        let initial = bytes.len();
        while !bytes.is_empty() {
            let result = time_left(deadline).and_then(|left| {
                self.stream.set_write_timeout(Some(left))?;
                self.stream.write(bytes)
            });
            match result {
                Ok(n) if n > 0 => bytes = &bytes[n..],
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                result => {
                    self.broken |= bytes.len() < initial;
                    return Err(result.err().unwrap_or_else(|| io::ErrorKind::WriteZero.into()));
                }
            }
        }
        Ok(())
    }

    #[cfg(test)]
    fn answer(&mut self, id: i32, limit: Duration) -> io::Result<Answer> {
        self.answer_before(id, Instant::now() + limit)
    }

    /// Reads the whole answer to command `id` before the shared deadline.
    fn answer_before(&mut self, id: i32, deadline: Instant) -> io::Result<Answer> {
        let mut body = self.reply(id, deadline)?;
        // A long answer, such as ListPlayers on a full server, comes split into full packets. The
        // rest follow straight away, so a short wait collects them without slowing short answers.
        // A short packet ends the answer, as does one too long to be a piece; silence after a full one only means
        // no more came in time.
        let mut last = body.len();
        let mut complete = true;
        let mut result = Ok(());
        while (SPLIT_AT..=SPLIT_MOST).contains(&last) {
            if body.len() >= MAX_ANSWER || Instant::now() >= deadline {
                complete = false;
                break;
            }
            match self.reply_within(id, deadline, MORE_WAIT) {
                Ok(more) => {
                    last = more.len();
                    let room = MAX_ANSWER - body.len();
                    if last > room {
                        body.extend_from_slice(&more[..room]);
                        complete = false;
                        break;
                    }
                    body.extend_from_slice(&more);
                }
                // A timeout inside a packet means the answer began and was cut off; one between packets is just its end.
                Err(e) if self.broken && matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                    result = Err(io::Error::new(io::ErrorKind::UnexpectedEof, "The RCON answer was cut off"));
                    break;
                }
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                    complete = false;
                    break;
                }
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        result?;
        // Decoded once, so a character split across two packets stays whole.
        Ok(Answer {
            text: String::from_utf8_lossy(&body).trim().to_string(),
            complete,
        })
    }

    /// The first packet of an answer, waiting up to the usual time but never past `deadline`.
    fn reply(&mut self, id: i32, deadline: Instant) -> io::Result<Vec<u8>> {
        self.reply_within(id, deadline, TIMEOUT)
    }

    /// The next packet of the answer to command `id`, waiting at most `wait` for its first byte and
    /// never past `deadline`. On a kept connection, the end of an earlier
    /// long answer can arrive after its wait ran out; it carries that command's id and is skipped.
    /// A server that doesn't echo ids answers with an id outside that range and is taken as is.
    fn reply_within(&mut self, id: i32, deadline: Instant, wait: Duration) -> io::Result<Vec<u8>> {
        for _ in 0..MAX_STALE {
            let (got, _, body) = self.read_until(deadline, wait)?;
            if !(CLIENT_ID + 1..id).contains(&got) {
                return Ok(body);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "The server kept sending old RCON answers",
        ))
    }

    /// Fills `buf`. A timeout after some of a packet was taken leaves the stream mid-packet, which
    /// is remembered so this connection isn't used again. `started` says part of it came already.
    /// `first_wait` can be shorter when looking for an optional continuation; all reads share `deadline`.
    fn fill(&mut self, buf: &mut [u8], started: bool, deadline: Instant, first_wait: Duration) -> io::Result<()> {
        let mut done = 0;
        let first_until = deadline.min(Instant::now() + first_wait);
        while done < buf.len() {
            let partial = started || done > 0;
            let until = if partial { deadline } else { first_until };
            let result = time_left(until).and_then(|left| {
                self.stream.set_read_timeout(Some(left))?;
                self.stream.read(&mut buf[done..])
            });
            match result {
                Ok(n) if n > 0 => done += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                result => {
                    self.broken |= partial;
                    return Err(result.err().unwrap_or_else(|| io::ErrorKind::UnexpectedEof.into()));
                }
            }
        }
        Ok(())
    }

    fn read_until(&mut self, deadline: Instant, wait: Duration) -> io::Result<(i32, i32, Vec<u8>)> {
        let mut len = [0u8; 4];
        self.fill(&mut len, false, deadline, wait)?;
        let size = i32::from_le_bytes(len);
        // A server controls this length, so reject anything malformed before allocating.
        if size < 10 || size as usize > MAX_PACKET {
            self.broken = true;
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad RCON packet size"));
        }
        let mut data = vec![0u8; size as usize];
        self.fill(&mut data, true, deadline, wait)?;
        let id = i32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        let kind = i32::from_le_bytes([data[4], data[5], data[6], data[7]]);
        Ok((id, kind, data[8..data.len() - 2].to_vec()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timed_out(error: io::Error) -> bool {
        matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
    }

    #[test]
    fn an_incomplete_login_frame_is_bound_by_the_login_deadline() {
        let (finished, wait) = std::sync::mpsc::channel();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let peer = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            stream.read_exact(&mut [0; 18]).unwrap(); // AUTH packet with a four-byte password.
            stream.write_all(&[10, 0]).unwrap();
            let _ = wait.recv_timeout(Duration::from_secs(2));
        });
        let start = Instant::now();
        let error = Rcon::connect_before(addr, "good", start + Duration::from_millis(250))
            .err()
            .unwrap();
        finished.send(()).unwrap();
        peer.join().unwrap();
        assert!(timed_out(error));
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn an_incomplete_stale_frame_retires_the_stream_without_sending() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        let mut client = Rcon {
            stream,
            last: CLIENT_ID,
            broken: false,
        };
        peer.write_all(&[10, 0]).unwrap();
        client.stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        assert_eq!(client.stream.peek(&mut [0]).unwrap(), 1, "stale input is already queued");
        let start = Instant::now();
        assert!(timed_out(
            client.send_before("Heartbeat", start + Duration::from_millis(100)).unwrap_err()
        ));
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(!client.is_open());
        drop(client);
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        assert_eq!(peer.read(&mut [0]).unwrap(), 0, "no command followed the partial frame");
    }

    /// A stand-in server: accepts `good`, then echoes one command back.
    fn fake_server(listener: std::net::TcpListener) {
        let (mut stream, _) = listener.accept().unwrap();
        let (_, _, password) = read_packet(&mut stream).unwrap();
        let id = if password == "good" { CLIENT_ID } else { -1 };
        stream.write_all(&packet(id, 2, "")).unwrap();
        if id == -1 {
            return;
        }
        let (_, _, command) = read_packet(&mut stream).unwrap();
        if command == "ListPlayers" {
            // A long answer in two packets, as a full server sends it.
            stream.write_all(&packet(CLIENT_ID, 0, &"a".repeat(4086))).unwrap();
            stream.write_all(&packet(CLIENT_ID, 0, "end")).unwrap();
            read_packet(&mut stream).unwrap();
            return;
        }
        stream.write_all(&packet(CLIENT_ID, 0, &format!("ran {command}"))).unwrap();
    }

    #[test]
    fn a_long_answer_in_several_packets_is_read_whole() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || fake_server(listener));
        let mut client = Rcon::connect(addr, "good").unwrap();
        let answer = client.command("ListPlayers").unwrap();
        assert_eq!(answer.len(), 4089);
        assert!(answer.ends_with("end"));
        client.stream.write_all(&packet(CLIENT_ID, EXEC, "done")).unwrap();
        server.join().unwrap();
    }

    /// A server that logs in, reads one command, then runs `script` on the stream.
    fn scripted(script: impl FnOnce(&mut TcpStream) + Send + 'static) -> (SocketAddr, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 64];
            let _ = stream.read(&mut buffer);
            stream.write_all(&packet(CLIENT_ID, 2, "")).unwrap();
            let _ = stream.read(&mut buffer);
            script(&mut stream);
        });
        (addr, server)
    }

    #[test]
    fn an_answer_that_stops_after_full_packets_is_not_confirmed_whole() {
        let (addr, server) = scripted(|stream| {
            stream.write_all(&packet(CLIENT_ID, 0, &"a".repeat(4086))).unwrap();
            std::thread::sleep(Duration::from_millis(900));
        });
        let mut client = Rcon::connect(addr, "good").unwrap();
        let answer = client.run_checked("ListPlayers").unwrap();
        assert_eq!(answer.text.len(), 4086);
        assert!(!answer.complete, "silence after a full packet doesn't confirm the end");
        server.join().unwrap();
    }

    #[test]
    fn a_short_last_packet_confirms_the_end() {
        let (addr, server) = scripted(|stream| {
            stream.write_all(&packet(CLIENT_ID, 0, &"a".repeat(4086))).unwrap();
            stream.write_all(&packet(CLIENT_ID, 0, "end")).unwrap();
            std::thread::sleep(Duration::from_millis(100));
        });
        let mut client = Rcon::connect(addr, "good").unwrap();
        let answer = client.run_checked("ListPlayers").unwrap();
        assert!(answer.complete && answer.text.ends_with("end"));
        server.join().unwrap();
    }

    /// As ASA sent them: GetChat's 4619 bytes, GetGameLog's 10443 and GetChat's 18633, each in one packet with nothing after it.
    #[test]
    fn an_answer_longer_than_a_piece_is_whole_and_not_waited_on() {
        for size in [4097, 4619, 10443, 18633] {
            let (addr, server) = scripted(move |stream| {
                stream.write_all(&packet(CLIENT_ID, 0, &"a".repeat(size))).unwrap();
                std::thread::sleep(Duration::from_millis(900));
            });
            let mut client = Rcon::connect(addr, "good").unwrap();
            let began = Instant::now();
            let answer = client.run_checked("GetGameLog").unwrap();
            let took = began.elapsed();
            assert!(
                answer.complete && answer.text.len() == size,
                "{size} bytes: complete {}, {} read",
                answer.complete,
                answer.text.len()
            );
            assert!(took < MORE_WAIT, "{size} bytes waited {took:?}");
            drop(client);
            server.join().unwrap();
        }
    }

    #[test]
    fn a_short_last_packet_cannot_exceed_the_answer_cap_or_mark_it_complete() {
        let (addr, server) = scripted(|stream| {
            stream.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
            let full = packet(CLIENT_ID, 0, &"a".repeat(4096));
            for _ in 0..MAX_ANSWER / 4096 - 1 {
                stream.write_all(&full).unwrap();
            }
            stream.write_all(&packet(CLIENT_ID, 0, &"a".repeat(4050))).unwrap();
            stream.write_all(&packet(CLIENT_ID, 0, &"b".repeat(80))).unwrap();
        });
        let mut client = Rcon::connect(addr, "good").unwrap();
        let answer = client.run_checked("ListPlayers").unwrap();
        assert_eq!(answer.text.len(), MAX_ANSWER);
        assert!(!answer.complete);
        server.join().unwrap();
    }

    #[test]
    fn a_slow_trickle_is_cut_off_at_the_overall_deadline() {
        let (addr, server) = scripted(|stream| {
            // Full packets 100 ms apart, never a gap long enough for the per-read wait to end it.
            for _ in 0..200 {
                if stream.write_all(&packet(CLIENT_ID, 0, &"a".repeat(4086))).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        let mut client = Rcon::connect(addr, "good").unwrap();
        let id = client.send("ListPlayers").unwrap();
        let started = Instant::now();
        // Cut between packets it is incomplete; if the deadline lands inside one, it is an error. Never whole.
        let answer = client.answer(id, Duration::from_millis(700));
        assert!(answer.is_err() || answer.is_ok_and(|answer| !answer.complete));
        assert!(started.elapsed() < Duration::from_secs(3), "took {:?}", started.elapsed());
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn bytes_trickled_inside_one_packet_hit_the_overall_deadline() {
        let (addr, server) = scripted(|stream| {
            // The length of a big packet, then its bytes one at a time: no read ever waits long.
            let whole = packet(CLIENT_ID, 0, &"a".repeat(4086));
            let _ = stream.write_all(&whole[..8]);
            for byte in &whole[8..] {
                if stream.write_all(&[*byte]).is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(30));
            }
        });
        let mut client = Rcon::connect(addr, "good").unwrap();
        let id = client.send("ListPlayers").unwrap();
        let started = Instant::now();
        assert!(
            client.answer(id, Duration::from_millis(600)).is_err(),
            "a packet that never finishes isn't an answer"
        );
        assert!(started.elapsed() < Duration::from_secs(3), "took {:?}", started.elapsed());
        assert!(!client.is_open(), "the stream is mid-packet");
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn a_character_split_across_two_packets_stays_whole() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 64];
            let _ = stream.read(&mut buffer);
            stream.write_all(&packet(CLIENT_ID, 2, "")).unwrap();
            let _ = stream.read(&mut buffer);
            // The two bytes of the accented e are C3 A9; the first packet ends after C3.
            let mut first = packet(CLIENT_ID, 0, &"a".repeat(SPLIT_AT - 1));
            let end = first.len() - 2;
            first.insert(end, 0xC3);
            let len = (first.len() - 4) as i32;
            first[..4].copy_from_slice(&len.to_le_bytes());
            let mut second = packet(CLIENT_ID, 0, "bc");
            second.insert(12, 0xA9);
            let len = (second.len() - 4) as i32;
            second[..4].copy_from_slice(&len.to_le_bytes());
            stream.write_all(&first).unwrap();
            stream.write_all(&second).unwrap();
            std::thread::sleep(Duration::from_millis(300));
        });
        let mut client = Rcon::connect(addr, "good").unwrap();
        let answer = client.command("ListPlayers").unwrap();
        assert!(answer.ends_with("\u{e9}bc"), "the character is intact");
        assert!(!answer.contains('\u{FFFD}'));
        server.join().unwrap();
    }

    #[test]
    fn logs_in_and_runs_a_command() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || fake_server(listener));
        let mut client = Rcon::connect(addr, "good").unwrap();
        assert_eq!(client.command("SaveWorld").unwrap(), "ran SaveWorld");
        server.join().unwrap();
    }

    #[test]
    fn a_kept_connection_skips_a_late_piece_of_an_earlier_answer_and_sees_a_close() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_packet(&mut stream).unwrap();
            stream.write_all(&packet(CLIENT_ID, 2, "")).unwrap();
            let (first, _, _) = read_packet(&mut stream).unwrap();
            stream.write_all(&packet(first, 0, "first")).unwrap();
            // Unasked, and with an id that says nothing.
            stream.write_all(&packet(0, 0, "stray")).unwrap();
            let (second, _, _) = read_packet(&mut stream).unwrap();
            stream.write_all(&packet(first, 0, "late piece")).unwrap();
            stream.write_all(&packet(second, 0, "second")).unwrap();
        });
        let mut client = Rcon::connect(addr, "good").unwrap();
        assert_eq!(client.command("one").unwrap(), "first");
        assert!(client.is_open());
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(client.command("two").unwrap(), "second");
        server.join().unwrap();
        let closed = (0..50).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            !client.is_open()
        });
        assert!(closed, "a connection the server closed is noticed");
    }

    /// Why a kept link can't be trusted for a stop: a server that no longer serves it, but leaves
    /// the socket open, looks the same as one that is idle.
    #[test]
    fn a_connection_the_server_stopped_serving_still_looks_open() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 64];
            let _ = stream.read(&mut buffer);
            stream.write_all(&packet(CLIENT_ID, 2, "")).unwrap();
            let _ = stream.read(&mut buffer);
            stream.write_all(&packet(CLIENT_ID + 1, 0, "once")).unwrap();
            // Silent from here, with the socket held open.
            let _ = wait.recv();
        });
        let mut client = Rcon::connect(addr, "good").unwrap();
        assert_eq!(client.command("one").unwrap(), "once");
        std::thread::sleep(Duration::from_millis(200));
        assert!(client.is_open(), "nothing tells an unserved link from an idle one");
        done.send(()).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn wrong_password_is_refused() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || fake_server(listener));
        let error = Rcon::connect(addr, "bad").err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        server.join().unwrap();
    }

    #[test]
    fn a_login_response_for_a_different_request_is_not_success() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            stream.read_exact(&mut [0; 18]).unwrap();
            let mut replies = packet(CLIENT_ID + 1, AUTH_RESPONSE, "");
            replies.extend_from_slice(&packet(-1, AUTH_RESPONSE, ""));
            stream.write_all(&replies).unwrap();
        });
        let error = Rcon::connect(addr, "good").err().expect("login should be refused");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        server.join().unwrap();
    }

    #[test]
    fn a_login_that_only_gets_empty_replies_gives_up() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 64];
            let _ = stream.read(&mut buffer);
            for _ in 0..50 {
                if stream.write_all(&packet(CLIENT_ID, 0, "")).is_err() {
                    break;
                }
            }
        });
        assert_eq!(Rcon::connect(addr, "good").err().unwrap().kind(), io::ErrorKind::InvalidData);
        server.join().unwrap();
    }

    #[test]
    fn packet_layout() {
        let p = packet(7, EXEC, "SaveWorld");
        assert_eq!(i32::from_le_bytes([p[0], p[1], p[2], p[3]]), 19);
        assert_eq!(p.len(), 23);
        assert_eq!(&p[12..21], b"SaveWorld");
    }

    #[test]
    fn a_packet_cut_short_by_a_timeout_retires_the_connection() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 64];
            let _ = stream.read(&mut buffer);
            stream.write_all(&packet(CLIENT_ID, 2, "")).unwrap();
            let _ = stream.read(&mut buffer);
            // A full first packet, then only the start of the next one.
            stream.write_all(&packet(CLIENT_ID, 0, &"a".repeat(4086))).unwrap();
            stream.write_all(&packet(CLIENT_ID, 0, "end")[..6]).unwrap();
            std::thread::sleep(Duration::from_millis(1500));
        });
        let mut client = Rcon::connect(addr, "good").unwrap();
        let error = client.command("ListPlayers").unwrap_err();
        assert_eq!(
            error.kind(),
            io::ErrorKind::UnexpectedEof,
            "a cut-off answer must not look complete"
        );
        assert!(!client.is_open(), "the half packet leaves the stream out of step");
        assert!(client.command("again").is_err());
        server.join().unwrap();
    }

    #[test]
    fn nul_or_oversized_password_and_command_are_rejected_before_sending() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        assert_eq!(Rcon::connect(addr, "bad\0pass").err().unwrap().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            Rcon::connect(addr, &"x".repeat(MAX_PACKET)).err().unwrap().kind(),
            io::ErrorKind::InvalidInput
        );
        let server = std::thread::spawn(move || fake_server(listener));
        let mut client = Rcon::connect(addr, "good").unwrap();
        let (sent, err) = client.run_checked("SaveWorld\0extra").unwrap_err();
        assert!(!sent && err.kind() == io::ErrorKind::InvalidInput);
        let (sent, err) = client.run_checked(&"x".repeat(MAX_PACKET)).unwrap_err();
        assert!(!sent && err.kind() == io::ErrorKind::InvalidInput);
        assert_eq!(client.command("SaveWorld").unwrap(), "ran SaveWorld");
        server.join().unwrap();
    }

    #[test]
    fn run_checked_reports_not_sent_when_server_already_closed() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_packet(&mut stream).unwrap();
            stream.write_all(&packet(CLIENT_ID, AUTH_RESPONSE, "")).unwrap();
            // Immediately close without reading any command.
        });
        let mut client = Rcon::connect(addr, "good").unwrap();
        server.join().unwrap();
        // Wait for FIN to arrive on loopback.
        for _ in 0..50 {
            if !client.is_open() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let (sent, err) = client.run_checked("SaveWorld").unwrap_err();
        assert!(!sent, "must not report command sent on an already-closed connection");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn control_characters_in_rcon_command_are_rejected_before_sending() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || fake_server(listener));
        let mut client = Rcon::connect(addr, "good").unwrap();
        for bad in [
            "Broadcast hi\nDoExit",
            "Broadcast hi\rDoExit",
            "Broadcast hi\r\nDoExit",
            "Broadcast \x1b[31mred",
            "Broadcast \x7fdel",
            "Broadcast\tTab",
        ] {
            let (sent, err) = client.run_checked(bad).unwrap_err();
            assert!(!sent, "must not send control-bearing command {bad:?}");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{bad:?}");
        }
        assert_eq!(client.command("SaveWorld").unwrap(), "ran SaveWorld");
        server.join().unwrap();
    }
}
