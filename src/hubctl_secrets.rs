//! `hubctl secrets`: the sealing key's recovery copy (LINUX_RELEASE_PLAN.md "Secrets and recovery").
//! These run on the host as the account that owns the state folder and never use the socket.
use ark_server_hub::state_dirs::{self, Recovery};
use std::io::{self, BufRead, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const USAGE: &str = "Use secrets status, secrets export-key FILE, secrets import-key FILE or secrets new-key --discard-unreadable, each with an optional --state DIR";
const MIN_PASSPHRASE: usize = 12;
const MAX_PASSPHRASE: usize = 4096;

fn scrub(bytes: &mut [u8]) {
    for byte in bytes {
        // SAFETY: each element in `bytes` is a valid, exclusively owned mutable byte.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Status,
    Export(PathBuf),
    Import(PathBuf),
    NewKey,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Command {
    pub action: Action,
    pub state: Option<PathBuf>,
}

pub fn parse(words: &[String]) -> Result<Command, String> {
    let mut state = None;
    let mut rest = Vec::new();
    let mut iter = words.iter();
    while let Some(word) = iter.next() {
        if word == "--state" {
            let dir = iter
                .next()
                .filter(|dir| !dir.starts_with("--"))
                .ok_or("Missing directory for --state")?;
            state = Some(PathBuf::from(dir));
        } else {
            rest.push(word.as_str());
        }
    }
    let action = match rest.as_slice() {
        ["status"] => Action::Status,
        ["export-key", file] if !file.starts_with("--") => Action::Export(PathBuf::from(file)),
        ["import-key", file] if !file.starts_with("--") => Action::Import(PathBuf::from(file)),
        ["new-key", "--discard-unreadable"] => Action::NewKey,
        ["new-key"] => {
            return Err("new-key makes a key that can't open anything sealed with the lost one. Try secrets import-key first, then add --discard-unreadable to confirm.".into())
        }
        _ => return Err(USAGE.into()),
    };
    Ok(Command { action, state })
}

/// Asks for a passphrase. `confirm` asks twice, as a typo would make the copy useless.
pub trait Passphrase {
    fn ask(&mut self, confirm: bool) -> io::Result<Vec<u8>>;
}

/// The terminal with echo off, or the first line of standard input when it is not a terminal.
pub struct Prompt;

impl Passphrase for Prompt {
    fn ask(&mut self, confirm: bool) -> io::Result<Vec<u8>> {
        use std::io::IsTerminal;
        let stdin = io::stdin();
        if !stdin.is_terminal() {
            return read_line(&mut stdin.lock());
        }
        let mut first = hidden("Passphrase: ")?;
        if confirm {
            let mut second = hidden("Passphrase again: ")?;
            let matches = second == first;
            scrub(&mut second);
            if !matches {
                scrub(&mut first);
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "The passphrases differ."));
            }
        }
        Ok(first)
    }
}

fn read_line(input: &mut dyn BufRead) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let mut line = Vec::new();
    input.take((MAX_PASSPHRASE + 2) as u64).read_until(b'\n', &mut line)?;
    while line.last().is_some_and(|byte| matches!(byte, b'\n' | b'\r')) {
        line.pop();
    }
    if line.len() > MAX_PASSPHRASE {
        scrub(&mut line);
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Passphrase exceeds {MAX_PASSPHRASE} bytes."),
        ));
    }
    Ok(line)
}

fn hidden(prompt: &str) -> io::Result<Vec<u8>> {
    use std::os::fd::AsRawFd;
    struct RestoreTermios {
        fd: libc::c_int,
        saved: libc::termios,
    }
    impl Drop for RestoreTermios {
        fn drop(&mut self) {
            // SAFETY: `self.saved` is initialized and `self.fd` is standard input.
            unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, &raw const self.saved) };
        }
    }
    let stdin = io::stdin();
    let fd = stdin.as_raw_fd();
    let mut saved = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: tcgetattr fills the termios it is given for the open standard input.
    if unsafe { libc::tcgetattr(fd, saved.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: tcgetattr succeeded, so the struct is initialized.
    let saved = unsafe { saved.assume_init() };
    let mut quiet = saved;
    quiet.c_lflag &= !libc::ECHO;
    quiet.c_lflag |= libc::ECHONL;
    eprint!("{prompt}");
    let _ = io::stderr().flush();
    // SAFETY: both termios values are initialized and fd is standard input.
    if unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &raw const quiet) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let _restore = RestoreTermios { fd, saved };
    read_line(&mut stdin.lock())
}

pub fn run(command: Command, passphrase: &mut dyn Passphrase, out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    let state = match command.state.map_or_else(state_dirs::state_dir, Ok) {
        Ok(state) => state,
        Err(error) => {
            let _ = writeln!(err, "{error}");
            return 2;
        }
    };
    match act(&command.action, &state, passphrase) {
        Ok(text) => {
            let _ = writeln!(out, "{text}");
            0
        }
        Err(error) => {
            let _ = writeln!(err, "{error}");
            1
        }
    }
}

fn act(action: &Action, state: &Path, passphrase: &mut dyn Passphrase) -> io::Result<String> {
    owned_here(state)?;
    match action {
        Action::Status => Ok(match state_dirs::recovery(state)? {
            Recovery::NoKey => "No sealing key yet: nothing has been sealed.".into(),
            Recovery::Unverified { .. } => state_dirs::recovery_advice(state).unwrap_or_default(),
            Recovery::Verified { key_id, verified } => {
                format!("Sealing key {key_id} has a recovery copy, verified at Unix time {verified}.")
            }
        }),
        Action::Export(file) => {
            let mut secret = passphrase.ask(true)?;
            if secret.len() < MIN_PASSPHRASE {
                scrub(&mut secret);
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("Use a passphrase of at least {MIN_PASSPHRASE} characters."),
                ));
            }
            let result = state_dirs::export_sealing_key(state, file, &secret);
            scrub(&mut secret);
            let id = result?;
            Ok(format!(
                "Wrote and verified a recovery copy of sealing key {id} to {}. Keep it and its passphrase apart, and outside the backups.",
                file.display()
            ))
        }
        Action::Import(file) => {
            let mut secret = passphrase.ask(false)?;
            let result = state_dirs::import_sealing_key(state, file, &secret);
            scrub(&mut secret);
            let id = result?;
            Ok(format!(
                "Sealing key {id} is in place. Restart the Hub to read the secrets it sealed."
            ))
        }
        Action::NewKey => {
            let (id, lost) = state_dirs::replace_lost_sealing_key(state)?;
            let lost = lost.map_or_else(String::new, |lost| {
                format!(" Secrets sealed with key {lost} stay unreadable until each is entered again.")
            });
            Ok(format!(
                "Started sealing key {id}.{lost} Run secrets export-key to keep a recovery copy."
            ))
        }
    }
}

/// The key file must belong to the account that runs the Hub, so only that account may work on it.
fn owned_here(state: &Path) -> io::Result<()> {
    let owner = std::fs::metadata(state)?.uid();
    // SAFETY: geteuid has no preconditions.
    if owner != unsafe { libc::geteuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} belongs to UID {owner}. Run this as that account, for example with sudo -u arkhub.",
                state.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;

    struct Given(Vec<&'static [u8]>);

    impl Passphrase for Given {
        fn ask(&mut self, _confirm: bool) -> io::Result<Vec<u8>> {
            Ok(self.0.remove(0).to_vec())
        }
    }

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(String::from).collect()
    }

    fn scratch(name: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("hubctl-secrets-{name}-{}-{n}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        dir
    }

    fn call(text: &str, state: &Path, given: Vec<&'static [u8]>) -> (u8, String, String) {
        let mut command = parse(&words(text)).unwrap();
        command.state = Some(state.to_path_buf());
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(command, &mut Given(given), &mut out, &mut err);
        (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
    }

    #[test]
    fn secrets_commands_parse_and_new_key_needs_its_confirmation() {
        assert_eq!(
            parse(&words("export-key /safe/copy --state /var/lib/hub")).unwrap(),
            Command {
                action: Action::Export("/safe/copy".into()),
                state: Some("/var/lib/hub".into())
            }
        );
        assert_eq!(parse(&words("status")).unwrap().action, Action::Status);
        assert_eq!(parse(&words("new-key --discard-unreadable")).unwrap().action, Action::NewKey);
        assert!(parse(&words("new-key")).unwrap_err().contains("import-key first"));
        for wrong in ["", "export-key", "import-key --state", "export-key a b", "rotate"] {
            assert!(parse(&words(wrong)).is_err(), "{wrong}");
        }
    }

    #[test]
    fn oversized_passphrase_input_is_rejected() {
        let huge = vec![b'a'; MAX_PASSPHRASE + 10];
        let mut cursor = io::Cursor::new(huge);
        let error = read_line(&mut cursor).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        let mut exact = vec![b'b'; MAX_PASSPHRASE];
        exact.extend_from_slice(b"\r\n");
        let mut cursor = io::Cursor::new(exact);
        assert_eq!(read_line(&mut cursor).unwrap().len(), MAX_PASSPHRASE);
    }

    #[test]
    fn secrets_export_status_and_import_bring_a_lost_key_back() {
        let state = scratch("state");
        let outside = scratch("copy");
        let copy = outside.join("key.wrapped");
        let (code, out, _) = call("status", &state, vec![]);
        assert_eq!((code, out.trim()), (0, "No sealing key yet: nothing has been sealed."));
        std::fs::write(state.join("config.json"), "{}").unwrap();
        let (code, out, err) = call("new-key --discard-unreadable", &state, vec![]);
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("Started sealing key"), "{out}");
        let (_, out, _) = call("status", &state, vec![]);
        assert!(out.contains("No verified recovery copy"), "{out}");

        let export = format!("export-key {}", copy.display());
        let (code, _, err) = call(&export, &state, vec![b"short"]);
        assert_eq!(code, 1);
        assert!(err.contains("at least 12"), "{err}");
        assert!(!copy.exists());
        let (code, out, err) = call(&export, &state, vec![b"correct horse battery"]);
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("verified a recovery copy"), "{out}");
        let (_, out, _) = call("status", &state, vec![]);
        assert!(out.contains("has a recovery copy"), "{out}");

        std::fs::remove_file(state.join("sealing.key")).unwrap();
        let import = format!("import-key {}", copy.display());
        let (code, _, err) = call(&import, &state, vec![b"wrong horse battery"]);
        assert_eq!(code, 1, "{err}");
        let (code, out, err) = call(&import, &state, vec![b"correct horse battery"]);
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("is in place"), "{out}");
        let (code, _, err) = call("new-key --discard-unreadable", &state, vec![]);
        assert_eq!(code, 1);
        assert!(err.contains("nothing was replaced"), "{err}");
        std::fs::remove_dir_all(state).unwrap();
        std::fs::remove_dir_all(outside).unwrap();
    }
}
