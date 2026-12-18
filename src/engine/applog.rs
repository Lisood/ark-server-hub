//! The app's own log file, written by a thread of its own.
use super::*;

/// Lines waiting for the log thread, and how many were left out because the disk fell behind.
struct WaitingLines {
    text: String,
    dropped: u64,
}

static WAITING_LINES: Mutex<WaitingLines> = Mutex::new(WaitingLines {
    text: String::new(),
    dropped: 0,
});
static LINES_WAITING: std::sync::Condvar = std::sync::Condvar::new();
/// The open log, shared by the log thread and a flush, such as the crash handler's.
static LOG_FILE: Mutex<Option<LogFile>> = Mutex::new(None);
static LOG_THREAD: AtomicBool = AtomicBool::new(false);
#[cfg(any(feature = "headless", test))]
static ECHO_TO_STDERR: AtomicBool = AtomicBool::new(false);
/// More than this waiting means the disk has stalled; later lines are counted rather than kept.
const LOG_WAITING_LIMIT: usize = 4 * 1024 * 1024;
/// The file is opened afresh this often, so a log deleted or moved by hand comes back.
const LOG_REOPEN: Duration = Duration::from_secs(60);

pub(super) struct LogFile {
    file: fs::File,
    size: u64,
    opened: Instant,
    /// When a full log that couldn't be set aside is tried again.
    rotate_after: Option<Instant>,
}

/// The level in brackets after the timestamp, so searching for "[Error]" finds every failure.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum LogLevel {
    Info,
    Warning,
    Error,
    Debug,
}

/// Words that mark a line as something going wrong, for lines written without a kind.
const WARNING_WORDS: [&str; 12] = [
    "couldn't",
    "Could not",
    "could not",
    "failed",
    "refused",
    "didn't",
    "wasn't",
    "can't",
    "isn't",
    "left out",
    "took over",
    "stopped after",
];

pub(super) fn level_of(line: &str) -> LogLevel {
    if WARNING_WORDS.iter().any(|word| line.contains(word)) {
        LogLevel::Warning
    } else {
        LogLevel::Info
    }
}

/// Keeps a line in the app's log file, as Info or, when it says something went wrong, Warning.
pub(crate) fn write_app_log(server: &str, line: &str) {
    write_app_log_as(level_of(line), server, line);
}

/// Keeps a line in the app's log file, starting afresh once the file gets large. The line goes to
/// a worker thread so the window can stay responsive while the disk writes.
pub(crate) fn write_app_log_as(level: LogLevel, server: &str, line: &str) {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let spawned = thread::Builder::new().name("log".into()).spawn(|| loop {
            {
                let mut waiting = lock(&WAITING_LINES);
                while waiting.text.is_empty() && waiting.dropped == 0 {
                    waiting = LINES_WAITING.wait(waiting).unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            }
            flush_app_log();
        });
        LOG_THREAD.store(spawned.is_ok(), Ordering::Release);
    });
    let stamped = log_line(level, server, line);
    {
        let mut waiting = lock(&WAITING_LINES);
        if waiting.text.len() + stamped.len() > LOG_WAITING_LIMIT {
            waiting.dropped += 1;
            return;
        }
        waiting.text.push_str(&stamped);
    }
    if LOG_THREAD.load(Ordering::Acquire) {
        LINES_WAITING.notify_one();
    } else {
        flush_app_log();
    }
}

/// Set before the foreground daemon starts, so the log worker also writes its progress to stderr.
#[cfg(any(feature = "headless", test))]
pub(crate) fn echo_app_log() {
    ECHO_TO_STDERR.store(true, Ordering::Release);
}

/// One line of the log, whatever line breaks the text holds, with the time's offset, as an hour repeats
/// when the clocks go back. The log viewer's `hub_tags` reads it.
pub(super) fn log_line(level: LogLevel, server: &str, line: &str) -> String {
    let server = server.replace(['\r', '\n'], " ");
    let line = line
        .trim_end_matches(['\r', '\n'])
        .replace("\r\n", "\n")
        .replace(['\r', '\n'], " | ");
    format!("{} [{level:?}][{server}] {line}\n", Local::now().format("%Y-%m-%d %H:%M:%S%:z"))
}

/// Writes every waiting line now, for closing and for a crash.
pub(crate) fn flush_app_log() {
    let mut file = lock(&LOG_FILE);
    write_waiting_lines(&mut file);
}

/// As `flush_app_log`, from the crash handler: the crash may be on the log thread while it holds
/// the file, so this waits a second at most and then writes with a handle of its own.
pub(crate) fn flush_app_log_after_crash() {
    let until = Instant::now() + Duration::from_secs(1);
    loop {
        match LOG_FILE.try_lock() {
            Ok(mut file) => return write_waiting_lines(&mut file),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => return write_waiting_lines(&mut poisoned.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) if Instant::now() < until => thread::sleep(Duration::from_millis(10)),
            Err(std::sync::TryLockError::WouldBlock) => return write_waiting_lines(&mut None),
        }
    }
}

fn write_waiting_lines(file: &mut Option<LogFile>) {
    let (mut text, dropped) = {
        let mut waiting = lock(&WAITING_LINES);
        (std::mem::take(&mut waiting.text), std::mem::take(&mut waiting.dropped))
    };
    if dropped > 0 {
        text.push_str(&log_line(
            LogLevel::Warning,
            "app",
            &format!("{dropped} log lines were left out because the disk fell behind."),
        ));
    }
    if !text.is_empty() {
        #[cfg(any(feature = "headless", test))]
        if ECHO_TO_STDERR.load(Ordering::Acquire) {
            let _ = std::io::stderr().lock().write_all(text.as_bytes());
        }
        write_log_text(file, &data_dir().join("Logs"), &text);
    }
}

pub(super) fn write_log_text(file: &mut Option<LogFile>, dir: &Path, text: &str) {
    let path = dir.join("hub.log");
    // Full logs keep their date in the name; the newest 15 within 30 days stay.
    static TIDIED: AtomicBool = AtomicBool::new(false);
    let mut tidy = !TIDIED.swap(true, Ordering::Relaxed);
    let mut rotate_after = file.as_ref().and_then(|open| open.rotate_after);
    if rotate_after.is_none_or(|at| Instant::now() >= at) && file.as_ref().is_some_and(|open| open.size > LOG_FILE_LIMIT) {
        *file = None;
        let kept = dir.join(format!("hub_{}.log", Local::now().format("%Y%m%d_%H%M%S")));
        // A program reading the log, such as a viewer following it, can keep it from being renamed.
        let set_aside = fs::rename(&path, &kept).is_ok() || copy_aside(&path, &kept).is_ok();
        rotate_after = (!set_aside).then(|| Instant::now() + LOG_REOPEN);
        tidy = set_aside;
    }
    if tidy {
        backup::prune_logs(dir, "hub_", backup::LOGS_KEPT, backup::LOG_DAYS, SystemTime::now());
    }
    if file.as_ref().is_some_and(|open| open.opened.elapsed() > LOG_REOPEN) {
        *file = None;
    }
    if file.is_none() {
        let _ = fs::create_dir_all(dir);
        *file = OpenOptions::new().create(true).append(true).open(&path).ok().map(|handle| {
            let size = handle.metadata().map_or(0, |m| m.len());
            LogFile {
                file: handle,
                size,
                opened: Instant::now(),
                rotate_after,
            }
        });
    }
    // Lines that can't be written are lost; there's nowhere else to tell. The next batch tries a fresh handle.
    let Some(open) = file else { return };
    match open.file.write_all(text.as_bytes()) {
        Ok(()) => open.size += text.len() as u64,
        Err(_) => *file = None,
    }
}

/// Copies the log to `kept`, then empties it. Nothing is lost when either fails.
fn copy_aside(log: &Path, kept: &Path) -> io::Result<()> {
    let done = fs::copy(log, kept).and_then(|_| OpenOptions::new().write(true).open(log)?.set_len(0));
    if done.is_err() {
        let _ = fs::remove_file(kept);
    }
    done
}

pub fn app_log_path() -> PathBuf {
    data_dir().join("Logs").join("hub.log")
}
