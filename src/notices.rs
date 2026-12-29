//! What happened while you weren't looking: crashes, finished updates and failures, kept for the
//! bell in the title bar. Nothing here touches the window, so the engine can add to it from any thread.
use crate::checks::RunLog;
use crate::engine::{lock, write_app_log_as, Engine, LogLevel};
use chrono::{DateTime, Local};
use std::collections::{HashSet, VecDeque};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, LazyLock, Mutex};
use std::thread::{self, JoinHandle};

/// Older notices drop off the end, so a server that crashes all night can't fill memory.
pub const KEPT: usize = 100;
/// How much of a notice's text is kept on disk, which with `KEPT` bounds the file.
const MOST_TEXT: usize = 2000;
/// A file bigger than this isn't one this app wrote.
pub const MOST_FILE: u64 = 2 * 1024 * 1024;

/// None means the file is absent. Bound the read even if it grows after opening.
pub(crate) fn read_file(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let file = match crate::ini::open_regular(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let too_big = || io::Error::new(io::ErrorKind::InvalidData, "the file is too large");
    if file.metadata()?.len() > MOST_FILE {
        return Err(too_big());
    }
    let mut json = Vec::new();
    file.take(MOST_FILE + 1).read_to_end(&mut json)?;
    if json.len() as u64 > MOST_FILE {
        return Err(too_big());
    }
    Ok(Some(json))
}

pub(crate) fn keep_unread_file(path: &Path) -> io::Result<PathBuf> {
    let name = path.file_name().ok_or_else(|| io::Error::other("missing filename"))?;
    #[cfg(target_os = "linux")]
    let directory = std::fs::File::open(path.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new(".")))?;
    let stamp = Local::now().timestamp_millis();
    let mut sequence = 0u64;
    loop {
        let mut sibling = name.to_os_string();
        sibling.push(format!(".unreadable-{stamp}-{sequence}"));
        let kept = path.with_file_name(&sibling);
        #[cfg(windows)]
        let moved = crate::paths::rename_new(path, &kept);
        #[cfg(target_os = "linux")]
        let moved = {
            use std::os::fd::AsFd;
            crate::linux::fs::rename_noreplace(directory.as_fd(), name, directory.as_fd(), &sibling)
        };
        #[cfg(not(any(windows, target_os = "linux")))]
        let moved: io::Result<()> = Err(io::Error::new(io::ErrorKind::Unsupported, "no non-replacing rename"));
        match moved {
            Ok(()) => return Ok(kept),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => sequence += 1,
            Err(error) => return Err(error),
        }
    }
}

/// A disk request is retried by its caller, so a panic there doesn't leave a service broken.
pub(crate) const DISK_THREAD: &str = "disk";

pub(crate) static BACKGROUND_FAILURES: LazyLock<Arc<BackgroundFailures>> = LazyLock::new(Arc::default);

/// The names of broken threads, from the panic hook to the host's reporter.
pub(crate) struct BackgroundFailures {
    send: mpsc::Sender<String>,
    receive: Mutex<Option<mpsc::Receiver<String>>>,
}

impl Default for BackgroundFailures {
    fn default() -> Self {
        let (send, receive) = mpsc::channel();
        Self {
            send,
            receive: Mutex::new(Some(receive)),
        }
    }
}

impl BackgroundFailures {
    /// The hook only sends into the unbounded channel; the panic line and stack are logged by the hook itself.
    /// The host side does all notice work. True when it is one to report.
    pub(crate) fn record(&self, on_main: bool, name: &str) -> bool {
        if on_main || name == DISK_THREAD {
            return false;
        }
        let _ = self.send.send(name.to_owned());
        true
    }

    pub(crate) fn start(&self, engine: &Arc<Engine>) -> Option<JoinHandle<()>> {
        let receive = lock(&self.receive).take()?;
        let engine = Arc::downgrade(engine);
        let worker = thread::Builder::new().name("background notices".into()).spawn(move || {
            let mut seen = HashSet::new();
            for name in receive {
                let Some(engine) = engine.upgrade() else { return };
                if !seen.insert(name.clone()) {
                    continue;
                }
                let key = format!("background-panic:{name}");
                let text = format!("Something went wrong in the background (the {name} thread), so part of the app may have stopped working. Restart the app when you can; servers keep running. The details are in the app log, hub.log.");
                // A failure in this run is news even if the same thread broke in an earlier run.
                engine.settle_notice(&key);
                engine.raise_notice(&key, None, Tone::Bad, &text);
                engine.toast_only_with(Tone::Bad, text);
                lock(&engine.notices).background_broken = true;
            }
        });
        match worker {
            Ok(worker) => Some(worker),
            Err(error) => {
                write_app_log_as(LogLevel::Error, "app", &format!("Background failures can't be reported: {error}"));
                None
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug, serde::Serialize, serde::Deserialize)]
pub enum Tone {
    Good,
    Info,
    Bad,
}

#[derive(Clone, Debug)]
pub struct Toast {
    pub tone: Tone,
    pub text: String,
}

#[cfg(test)]
impl std::ops::Deref for Toast {
    type Target = str;

    fn deref(&self) -> &str {
        &self.text
    }
}

#[derive(Clone, Debug)]
pub struct Notice {
    pub id: u64,
    pub at: DateTime<Local>,
    pub tone: Tone,
    /// The server's name, or empty for the app itself.
    pub server: String,
    /// Stays the same when a server is renamed or moved, so a click still finds it.
    pub endpoint: String,
    pub text: String,
    pub read: bool,
    /// From before this start of the app. The same thing happening again since is news, and is posted afresh.
    pub earlier: bool,
    /// A stable id for a condition that is still true, such as a failing check. Empty for an event. At most
    /// one notice per key, removed by `settle` once the condition has passed.
    pub key: String,
    /// Put away by hand. The notice stays while the condition lasts, so the same event isn't shown again.
    pub dismissed: bool,
    /// The run whose log a click opens. None opens the server's Overview.
    pub log: Option<RunLog>,
}

/// A notice as the file keeps it.
#[derive(serde::Serialize, serde::Deserialize)]
struct OnDisk {
    /// Milliseconds since 1970.
    at: i64,
    tone: Tone,
    server: String,
    endpoint: String,
    text: String,
    read: bool,
    // Left out for an event, so such a file reads in the legacy event format.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    key: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    dismissed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    log: Option<RunLog>,
}

/// `text` without what follows the site in a web address, as a webhook link's path is its password, and
/// cut to what the file keeps.
pub(crate) fn kept_text(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (before, after) = rest.split_at(at + 3);
        out.push_str(before);
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')'))
            .unwrap_or(after.len());
        let site = after[..end].split(['/', '?', '#']).next().unwrap_or_default();
        out.push_str(site.rsplit('@').next().unwrap_or_default());
        rest = &after[end..];
    }
    out.push_str(rest);
    out.truncate(out.floor_char_boundary(MOST_TEXT));
    out
}

#[derive(Default)]
pub struct Notices {
    list: VecDeque<Notice>,
    next: u64,
    /// Told of every change, so the list is kept on disk.
    changes: Option<mpsc::Sender<()>>,
    /// Conditions that recovered before their saved notice could be read.
    settling_while_loading: Option<HashSet<String>>,
    /// Stays true even if a notice is dismissed, so the desktop can still offer a restart.
    pub(crate) background_broken: bool,
}

impl Notices {
    pub fn tell_of_changes(&mut self, changes: mpsc::Sender<()>) {
        self.changes = Some(changes);
        self.settling_while_loading = Some(HashSet::new());
    }

    pub fn finished_loading(&mut self) {
        self.settling_while_loading = None;
    }

    /// An earlier run's notices are being read back.
    pub fn loading(&self) -> bool {
        self.settling_while_loading.is_some()
    }

    fn changed(&self) {
        if let Some(changes) = &self.changes {
            let _ = changes.send(());
        }
    }

    /// What the file keeps.
    pub fn to_json(&self) -> Vec<u8> {
        let kept: Vec<OnDisk> = self
            .list
            .iter()
            .map(|n| OnDisk {
                at: n.at.timestamp_millis(),
                tone: n.tone,
                server: kept_text(&n.server),
                endpoint: n.endpoint.clone(),
                text: kept_text(&n.text),
                read: n.read,
                key: n.key.clone(),
                dismissed: n.dismissed,
                log: n.log.clone(),
            })
            .collect();
        serde_json::to_vec(&kept).unwrap_or_default()
    }

    /// Puts an earlier run's notices behind those of this one, if the whole file is readable.
    pub fn bring_back(&mut self, json: &[u8]) -> io::Result<()> {
        let kept: Vec<OnDisk> = serde_json::from_slice(json).map_err(io::Error::other)?;
        let dated = kept
            .into_iter()
            .map(|old| {
                let at = DateTime::from_timestamp_millis(old.at)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid notice timestamp"))?;
                Ok((old, at))
            })
            .collect::<io::Result<Vec<_>>>()?;
        for (old, at) in dated {
            if !old.key.is_empty()
                && self
                    .settling_while_loading
                    .as_ref()
                    .is_some_and(|settled| settled.contains(&old.key))
            {
                self.changed();
                continue;
            }
            if !old.key.is_empty() && self.keys().any(|key| key == old.key) {
                continue;
            }
            self.next += 1;
            self.list.push_back(Notice {
                id: self.next,
                at: at.with_timezone(&Local),
                tone: old.tone,
                server: old.server,
                endpoint: old.endpoint,
                text: old.text,
                read: old.read,
                earlier: true,
                key: old.key,
                dismissed: old.dismissed,
                log: old.log,
            });
        }
        self.trim();
        Ok(())
    }

    /// Changes whenever a notice is added or removed.
    pub fn seen(&self) -> (u64, usize) {
        (self.next, self.list.len())
    }

    /// False when the same notice was already added in the last 10 minutes, so a failure that
    /// keeps repeating is written to the app's log once rather than every time. Crashes are the same however long
    /// each run lasted, and the latest is the one that stays.
    pub fn push(&mut self, tone: Tone, server: &str, endpoint: &str, text: impl Into<String>) -> bool {
        self.next += 1;
        let text = text.into();
        let now = Local::now();
        let end = crate::supervise::repeated_end(&text);
        let same = |n: &Notice| n.text == text || end.is_some() && crate::supervise::repeated_end(&n.text) == end;
        let recent =
            |n: &Notice| n.key.is_empty() && !n.earlier && same(n) && n.endpoint == endpoint && now - n.at < chrono::TimeDelta::minutes(10);
        let fresh = !self.list.iter().any(&recent);
        // One failure repeating within those 10 minutes is one notice that moves to the top. Older ones stay,
        // so a crash at night isn't merged away by the planned restart after it.
        self.list.retain(|n| !recent(n));
        self.list.push_front(Notice {
            id: self.next,
            at: now,
            tone,
            server: server.to_string(),
            endpoint: endpoint.to_string(),
            text,
            read: false,
            earlier: false,
            key: String::new(),
            dismissed: false,
            log: None,
        });
        self.trim();
        self.changed();
        fresh
    }

    /// Drops the oldest events past `KEPT`. A lasting condition stays while it lasts, as its source bounds them
    /// and dropping one would bring it back as news at the next check.
    fn trim(&mut self) {
        let mut events = 0;
        self.list.retain(|n| {
            events += usize::from(n.key.is_empty());
            !n.key.is_empty() || events <= KEPT
        });
    }

    /// Keeps one notice for the condition `key` while it lasts. True when it is new or now reads differently,
    /// which moves it to the top unread. The same notice again, also one from an earlier run, is left as it is.
    pub fn raise(&mut self, key: &str, tone: Tone, server: &str, endpoint: &str, text: impl Into<String>) -> bool {
        let text = text.into();
        let same = |n: &Notice| n.key == key && n.tone == tone && n.server == server && n.endpoint == endpoint && n.text == text;
        if self.list.iter().any(same) {
            return false;
        }
        self.list.retain(|n| n.key != key);
        self.next += 1;
        self.list.push_front(Notice {
            id: self.next,
            at: Local::now(),
            tone,
            server: server.to_string(),
            endpoint: endpoint.to_string(),
            text,
            read: false,
            earlier: false,
            key: key.to_string(),
            dismissed: false,
            log: None,
        });
        self.changed();
        true
    }

    /// Gives the notice kept for `key` other words without making it news. False when there is none. Not saved for
    /// it: the words can hold a size that differs every time, and are worked out anew after a restart.
    pub(crate) fn reword(&mut self, key: &str, tone: Tone, server: &str, text: &str) -> bool {
        let Some(notice) = self.list.iter_mut().find(|n| n.key == key) else {
            return false;
        };
        notice.tone = tone;
        if notice.server != server || notice.text != text {
            (notice.server, notice.text) = (server.to_owned(), text.to_owned());
        }
        true
    }

    /// Adds to the newest notice saying `text` about the server: the run whose log a click opens, and whether a smart
    /// check shows the same cause, as the bell then counts it once.
    pub(crate) fn link(&mut self, endpoint: &str, text: &str, log: Option<RunLog>, covered: bool) {
        if let Some(notice) = self.list.iter_mut().find(|n| n.endpoint == endpoint && n.text == text) {
            notice.log = log;
            notice.read |= covered;
            self.changed();
        }
    }

    /// Puts the condition `key` away for as long as it lasts.
    pub(crate) fn put_away(&mut self, key: &str) {
        if let Some(notice) = self.list.iter_mut().find(|n| n.key == key) {
            (notice.dismissed, notice.read) = (true, true);
            self.changed();
        }
    }

    /// Whether an event saying `text` about the server was told at or after `since`, in seconds since 1970.
    pub(crate) fn told_since(&self, endpoint: &str, text: &str, since: i64) -> bool {
        self.list
            .iter()
            .any(|n| n.key.is_empty() && n.endpoint == endpoint && n.text == text && n.at.timestamp() >= since)
    }

    pub(crate) fn is_put_away(&self, key: &str) -> bool {
        self.list.iter().any(|n| n.dismissed && n.key == key)
    }

    /// Removes the notice for `key`, as its condition has passed. True when there was one.
    pub fn settle(&mut self, key: &str) -> bool {
        if key.is_empty() {
            return false;
        }
        if let Some(settled) = &mut self.settling_while_loading {
            settled.insert(key.to_owned());
        }
        let before = self.list.len();
        self.list.retain(|n| n.key != key);
        let settled = self.list.len() != before;
        if settled {
            self.changed();
        }
        settled
    }

    /// The keys of the conditions notices are kept for.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.list.iter().map(|n| n.key.as_str()).filter(|key| !key.is_empty())
    }

    /// Newest first.
    pub fn list(&self) -> &VecDeque<Notice> {
        &self.list
    }

    #[cfg(test)]
    pub fn unread(&self) -> usize {
        self.list.iter().filter(|n| !n.read).count()
    }

    pub fn unread_bad(&self) -> bool {
        self.list.iter().any(|n| !n.read && n.tone == Tone::Bad)
    }

    pub fn mark_all_read(&mut self) {
        self.list.iter_mut().for_each(|n| n.read = true);
        self.changed();
    }

    pub fn dismiss(&mut self, id: u64) {
        self.list.retain(|n| n.id != id);
        self.changed();
    }

    pub fn clear(&mut self) {
        self.list.clear();
        self.changed();
    }
}

/// Toasts that report something going wrong, which are worth keeping after the toast fades.
pub fn sounds_failed(text: &str) -> bool {
    [
        "Could not",
        "could not",
        "couldn't",
        "failed",
        "refused",
        "doesn't hold",
        "Stop ",
        "Wait ",
    ]
    .iter()
    .any(|word| text.contains(word))
}

/// "just now", "5 min ago", "3 h ago", then the date.
pub fn when(at: DateTime<Local>, now: DateTime<Local>) -> String {
    let seconds = (now - at).num_seconds().max(0);
    match seconds {
        0..60 => "just now".to_string(),
        60..3600 => format!("{} min ago", seconds / 60),
        3600..86_400 => format!("{} h ago", seconds / 3600),
        _ => at.format("%a %-d %b %Y, %H:%M").to_string(),
    }
}

/// The clock time, as hub.log and Discord have it.
pub fn exactly(at: DateTime<Local>) -> String {
    at.format("%a %-d %b %Y, %H:%M:%S").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_condition_settled_during_loading_is_removed_from_disk() {
        let mut earlier = Notices::default();
        earlier.raise("failure", Tone::Bad, "", "", "Failed");
        let mut current = Notices::default();
        let (send, changed) = mpsc::channel();
        current.tell_of_changes(send);
        assert!(!current.settle("failure"));
        current.bring_back(&earlier.to_json()).unwrap();
        current.finished_loading();
        assert!(current.list().is_empty());
        assert_eq!(changed.try_recv(), Ok(()));
    }

    #[test]
    fn a_background_failure_is_reported_once_without_a_window() {
        let engine = crate::engine::Engine::new(crate::config::Config::default(), false);
        let failures = BackgroundFailures::default();
        assert!(failures.record(false, "test background worker"));
        let worker = failures.start(&engine).unwrap();
        assert!(failures.record(false, "test background worker"));
        assert!(!failures.record(false, DISK_THREAD));
        assert!(!failures.record(true, "main"));
        drop(failures);
        worker.join().unwrap();
        let notices = lock(&engine.notices);
        assert_eq!(notices.list().len(), 1);
        assert_eq!(notices.list()[0].tone, Tone::Bad);
        assert!(notices.list()[0].text.contains("the test background worker thread"));
        assert_eq!(notices.keys().collect::<Vec<_>>(), ["background-panic:test background worker"]);
        assert!(notices.background_broken);
        assert_eq!(lock(&engine.toasts).len(), 1);
    }

    #[test]
    fn newest_comes_first_repeats_merge_and_the_list_stays_short() {
        let mut notices = Notices::default();
        assert!(notices.push(Tone::Bad, "Alpha", "a", "Crashed"));
        assert!(notices.push(Tone::Good, "Beta", "b", "Up"));
        assert!(!notices.push(Tone::Bad, "Alpha", "a", "Crashed"), "a repeat isn't logged again");
        let texts: Vec<_> = notices.list().iter().map(|n| (n.server.as_str(), n.text.as_str())).collect();
        assert_eq!(texts, [("Alpha", "Crashed"), ("Beta", "Up")]);
        assert_eq!(notices.unread(), 2);
        assert!(notices.unread_bad());
        notices.mark_all_read();
        assert_eq!(notices.unread(), 0);
        assert!(!notices.unread_bad());
        let id = notices.list()[0].id;
        notices.dismiss(id);
        assert_eq!(notices.list().len(), 1);
        for i in 0..KEPT + 20 {
            notices.push(Tone::Info, "", "", format!("{i}"));
        }
        assert_eq!(notices.list().len(), KEPT);
        assert_eq!(notices.list()[0].text, format!("{}", KEPT + 19));
        notices.clear();
        assert!(notices.list().is_empty());
    }

    #[test]
    fn crashes_soon_after_each_other_are_one_row_however_long_each_run_lasted() {
        let mut notices = Notices::default();
        let mut push = |text: &str| notices.push(Tone::Bad, "Alpha", "a", text);
        assert!(push("Crashed after 3 h 12 min. Starting it again."));
        assert!(!push("Crashed after 40 seconds. Starting it again."), "no second post");
        assert!(!push("Crashed. Starting it again in 5 minutes."));
        assert!(!push("Crashed after 58 seconds. Starting it again in 5 minutes."));
        assert!(push("Didn't start. The game closed 20 seconds after it was started."));
        assert!(!push(
            "Didn't start. The game closed soon after it was started. ArkAPI doesn't support this game build yet."
        ));
        assert!(push("Crashed 5 times in a row soon after starting."), "Keep running slowed down");
        assert!(push("Crashed after 9 min, during its restart countdown. The restart goes ahead."));
        assert!(push("Didn't start: the folder is gone"));
        let texts: Vec<_> = notices.list().iter().map(|n| n.text.as_str()).collect();
        assert_eq!(texts.len(), 5);
        assert_eq!(
            texts[4], "Crashed after 58 seconds. Starting it again in 5 minutes.",
            "the latest run's time"
        );
        assert!(notices.push(Tone::Bad, "Beta", "b", "Crashed after 40 seconds. Starting it again."));
    }

    #[test]
    fn the_same_notice_an_hour_apart_keeps_both_rows() {
        let mut notices = Notices::default();
        notices.push(Tone::Bad, "Alpha", "a", "Stopped");
        notices.list[0].at -= chrono::TimeDelta::hours(1);
        assert!(notices.push(Tone::Bad, "Alpha", "a", "Stopped"));
        assert_eq!(notices.list().len(), 2, "a crash at 01:12 isn't merged into the restart at 03:10");
    }

    #[test]
    fn the_bell_comes_back_after_a_restart() {
        let mut before = Notices::default();
        before.push(
            Tone::Bad,
            "Alpha",
            "a",
            "Crashed at https://discord.com/api/webhooks/12/SECRETTOKEN?x=1, then again",
        );
        before.push(Tone::Good, "Beta", "b", "Up");
        before.mark_all_read();
        before.push(Tone::Bad, "", "", "Late");
        let json = before.to_json();
        assert!(
            !String::from_utf8_lossy(&json).contains("SECRETTOKEN"),
            "a webhook link's path is its password"
        );
        let mut after = Notices::default();
        after.push(Tone::Info, "", "", "This start");
        after.bring_back(&json).unwrap();
        let rows: Vec<_> = after.list().iter().map(|n| (n.text.as_str(), n.tone, n.read)).collect();
        assert_eq!(
            rows,
            [
                ("This start", Tone::Info, false),
                ("Late", Tone::Bad, false),
                ("Up", Tone::Good, true),
                ("Crashed at https://discord.com then again", Tone::Bad, true)
            ]
        );
        assert_eq!(after.list()[1].at.timestamp_millis(), before.list()[0].at.timestamp_millis());
        let mut ids: Vec<u64> = after.list().iter().map(|n| n.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 4, "dismissing one never dismisses another");
        assert!(
            after.push(Tone::Bad, "", "", "Late"),
            "the same failure after a restart is news again, so its alert is sent"
        );
        // Anything else in the file's place adds nothing.
        for junk in [&b""[..], b"{}", b"[{\"at\":1}]", b"\xff\xfe"] {
            let mut fresh = Notices::default();
            assert!(fresh.bring_back(junk).is_err());
            assert!(fresh.list().is_empty());
        }
    }

    #[test]
    fn a_kept_condition_has_one_notice_until_it_settles_and_survives_a_restart() {
        let mut notices = Notices::default();
        assert!(notices.raise("check:ports:a", Tone::Bad, "Alpha", "a", "Ports clash"));
        assert!(
            !notices.raise("check:ports:a", Tone::Bad, "Alpha", "a", "Ports clash"),
            "the same again is no news"
        );
        notices.push(Tone::Bad, "Alpha", "a", "Ports clash");
        assert_eq!(
            notices.list().len(),
            2,
            "an event with the same words doesn't replace the condition"
        );
        notices.mark_all_read();
        assert!(notices.raise("check:ports:a", Tone::Bad, "Alpha", "a", "Ports clash with Beta"));
        assert_eq!(notices.list().len(), 2, "still one per key");
        assert!(!notices.list()[0].read && notices.list()[0].key == "check:ports:a");
        let mut after = Notices::default();
        after.bring_back(&notices.to_json()).unwrap();
        assert_eq!(after.keys().collect::<Vec<_>>(), ["check:ports:a"]);
        assert!(
            !after.raise("check:ports:a", Tone::Bad, "Alpha", "a", "Ports clash with Beta"),
            "a condition still true after a restart isn't news"
        );
        assert!(after.settle("check:ports:a"));
        assert!(!after.settle("check:ports:a"));
        assert_eq!(after.list().len(), 1, "the event stays");
        assert!(after.keys().next().is_none());
        assert!(
            !String::from_utf8_lossy(&after.to_json()).contains("\"key\""),
            "an event is written in the legacy event format"
        );
    }

    #[test]
    fn a_condition_put_away_stays_away_after_a_restart_until_it_settles() {
        let mut notices = Notices::default();
        notices.raise("check:crashed:1:a", Tone::Bad, "Alpha", "a", "Alpha crashed");
        notices.put_away("check:crashed:1:a");
        assert!(!notices.unread_bad());
        assert!(notices.reword("check:crashed:1:a", Tone::Bad, "Alpha", "Alpha crashed at 14:02"));
        assert!(!notices.unread_bad(), "other words are no news");
        assert!(!notices.reword("check:crashed:2:a", Tone::Bad, "Alpha", "Alpha crashed"));
        let mut after = Notices::default();
        after.bring_back(&notices.to_json()).unwrap();
        assert!(after.is_put_away("check:crashed:1:a"));
        assert!(!after.is_put_away("check:crashed:2:a"), "the next one shows");
        after.settle("check:crashed:1:a");
        assert!(!after.is_put_away("check:crashed:1:a"));
    }

    #[test]
    fn a_linked_event_keeps_its_log_and_counts_once() {
        let run = RunLog {
            from: 1,
            to: 2,
            file: "ShooterGame".into(),
        };
        let mut notices = Notices::default();
        notices.push(Tone::Bad, "Alpha", "a", "Crashed");
        assert!(
            !String::from_utf8_lossy(&notices.to_json()).contains("\"log\""),
            "as earlier versions wrote it"
        );
        notices.link("b", "Crashed", Some(run.clone()), true);
        assert!(notices.unread_bad(), "another server's");
        notices.link("a", "Crashed", Some(run.clone()), false);
        assert!(notices.unread_bad(), "nothing else shows it");
        notices.link("a", "Crashed", Some(run.clone()), true);
        assert!(!notices.unread_bad());
        let mut after = Notices::default();
        after.bring_back(&notices.to_json()).unwrap();
        assert_eq!(after.list()[0].log, Some(run));
    }

    #[test]
    fn events_never_push_out_a_lasting_condition() {
        let mut notices = Notices::default();
        assert!(notices.raise("check:install:a", Tone::Bad, "Alpha", "a", "Not installed"));
        for i in 0..KEPT + 5 {
            notices.push(Tone::Info, "", "", format!("{i}"));
        }
        assert_eq!(notices.keys().collect::<Vec<_>>(), ["check:install:a"]);
        assert_eq!(notices.list().len(), KEPT + 1, "the events are still bounded");
        assert!(
            !notices.raise("check:install:a", Tone::Bad, "Alpha", "a", "Not installed"),
            "so it isn't news again"
        );
        let mut after = Notices::default();
        after.bring_back(&notices.to_json()).unwrap();
        assert_eq!(after.keys().count(), 1);
    }

    #[test]
    fn the_kept_list_stays_bounded() {
        let mut notices = Notices::default();
        for i in 0..KEPT {
            notices.push(Tone::Bad, "Alpha", "a", format!("{i} {}", "x".repeat(50_000)));
        }
        let json = notices.to_json();
        assert!((json.len() as u64) < MOST_FILE, "{}", json.len());
        notices.bring_back(&json).unwrap();
        assert_eq!(notices.list().len(), KEPT, "the newest stay");
        assert!(!notices.list()[0].earlier);
    }

    #[test]
    fn an_older_notice_is_dated_as_the_rest_of_the_app_is() {
        let at = chrono::NaiveDate::from_ymd_opt(2026, 11, 24)
            .unwrap()
            .and_hms_opt(2, 50, 7)
            .unwrap()
            .and_local_timezone(Local)
            .unwrap();
        assert_eq!(when(at, at + chrono::TimeDelta::days(2)), "Tue 24 Nov 2026, 02:50");
        assert_eq!(exactly(at), "Tue 24 Nov 2026, 02:50:07", "which hub.log's lines can be matched to");
    }

    #[test]
    fn failures_are_told_from_good_news_by_their_words() {
        for failed in [
            "Could not save settings: full",
            "The mods couldn't be updated",
            "The test failed: 404",
            "Steam refused the login",
            "That folder doesn't hold an ARK server",
            "Stop the server first",
            "Wait for the current restore to finish first.",
        ] {
            assert!(sounds_failed(failed), "{failed}");
        }
        for fine in [
            "Copied",
            "World saved",
            "Stopping servers, the app closes when they have stopped",
            "Server folder moved",
            "Waiting updates cancelled",
        ] {
            assert!(!sounds_failed(fine), "{fine}");
        }
    }

    #[test]
    fn times_read_plainly() {
        let now = Local::now();
        assert_eq!(when(now, now), "just now");
        assert_eq!(when(now - chrono::TimeDelta::minutes(5), now), "5 min ago");
        assert_eq!(when(now - chrono::TimeDelta::hours(3), now), "3 h ago");
        assert!(when(now - chrono::TimeDelta::days(3), now).contains(':'));
    }

    #[test]
    fn settle_empty_key_preserves_event_notices_and_loading_state() {
        let mut earlier = Notices::default();
        earlier.push(Tone::Bad, "Alpha", "a", "Old crash");
        let saved = earlier.to_json();

        let (tx, _rx) = mpsc::channel();
        let mut notices = Notices::default();
        notices.tell_of_changes(tx);
        notices.push(Tone::Info, "Alpha", "a", "Live event");
        assert!(!notices.settle(""));
        assert_eq!(notices.list().len(), 1);
        notices.bring_back(&saved).unwrap();
        assert_eq!(notices.list().len(), 2, "saved event notice must not be dropped by settle(\"\")");
    }
}
