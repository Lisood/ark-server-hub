//! The line world backups wait in, so twelve servers backing up on the hour don't all write to the same drive at once.
use super::lock;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// World backups written at the same time.
const AT_ONCE: usize = 2;
/// A line that hasn't moved for this long is held up by a drive that doesn't answer, and gets one more place until fewer
/// than `AT_ONCE` are being written again. It is well under the time an update waits for a backup.
const STUCK: Duration = Duration::from_secs(15 * 60);
/// How often a waiting backup looks whether it was called off.
const LOOK: Duration = Duration::from_millis(250);

pub(crate) struct BackupLine {
    line: Mutex<Line>,
    moved: Condvar,
}

struct Line {
    running: Vec<Place>,
    waiting: Vec<Place>,
    /// Places on top of `AT_ONCE`, for those that drives which don't answer hold.
    extra: usize,
    next: u64,
    moved_at: Instant,
    stuck: Duration,
}

/// One backup in the line, or being written.
struct Place {
    /// Whether it can wait (a timed one), then its number, so the lowest goes first.
    order: (bool, u64),
    server: String,
    since: Instant,
    told: bool,
}

impl Line {
    fn full(&self) -> bool {
        self.running.len() >= AT_ONCE + self.extra
    }

    fn place(&mut self, timed: bool, server: &str) -> Place {
        self.next += 1;
        Place {
            order: (timed, self.next),
            server: server.into(),
            since: Instant::now(),
            told: false,
        }
    }
}

/// Leave to write a backup, until dropped. Its holder never waits for another server.
pub(crate) struct Turn(Arc<BackupLine>, u64);

impl Drop for Turn {
    fn drop(&mut self) {
        let mut line = lock(&self.0.line);
        line.running.retain(|place| place.order.1 != self.1);
        if line.running.len() < AT_ONCE {
            line.extra = 0;
        }
        line.moved_at = Instant::now();
        drop(line);
        self.0.moved.notify_all();
    }
}

impl Default for BackupLine {
    fn default() -> Self {
        Self::stuck_after(STUCK)
    }
}

impl BackupLine {
    fn stuck_after(stuck: Duration) -> Self {
        Self {
            line: Mutex::new(Line {
                running: Vec::new(),
                waiting: Vec::new(),
                extra: 0,
                next: 0,
                moved_at: Instant::now(),
                stuck,
            }),
            moved: Condvar::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_stuck_for_test(&self, stuck: Duration) {
        lock(&self.line).stuck = stuck;
    }

    fn take(self: &Arc<Self>, line: &mut Line, place: Place) -> Turn {
        let turn = Turn(self.clone(), place.order.1);
        line.moved_at = Instant::now();
        line.running.push(Place {
            since: line.moved_at,
            told: false,
            ..place
        });
        turn
    }

    /// The servers whose backup has been written, or has waited, for so long that a drive may not be answering, and
    /// whether it is being written. Each is given once.
    pub(crate) fn slow(&self) -> Vec<(String, bool)> {
        let mut line = lock(&self.line);
        let Line {
            running, waiting, stuck, ..
        } = &mut *line;
        let running = running.iter_mut().map(|place| (place, true));
        running
            .chain(waiting.iter_mut().map(|place| (place, false)))
            .filter(|(place, _)| !place.told && place.since.elapsed() >= *stuck)
            .map(|(place, running)| {
                place.told = true;
                (place.server.clone(), running)
            })
            .collect()
    }

    /// A turn for a backup of `server` if there is one now, and nobody ahead.
    pub(crate) fn try_enter(self: &Arc<Self>, timed: bool, server: &str) -> Option<Turn> {
        let mut line = lock(&self.line);
        let ahead = line.waiting.iter().any(|other| other.order.0 <= timed);
        if line.full() || ahead {
            return None;
        }
        let place = line.place(timed, server);
        Some(self.take(&mut line, place))
    }

    /// Waits for a turn. A backup somebody waits for goes ahead of timed ones. None once `called_off`, which is asked with
    /// the line let go.
    pub(crate) fn enter(self: &Arc<Self>, timed: bool, server: &str, called_off: impl Fn() -> bool) -> Option<Turn> {
        let mut line = lock(&self.line);
        let place = line.place(timed, server);
        let order = place.order;
        line.waiting.push(place);
        loop {
            let first = line.waiting.iter().map(|other| other.order).min() == Some(order);
            if first && line.full() && line.moved_at.elapsed() >= line.stuck {
                line.extra += 1;
            }
            let place = line.waiting.iter().position(|other| other.order == order);
            if let Some(place) = place.filter(|_| first && !line.full()) {
                let place = line.waiting.remove(place);
                let turn = self.take(&mut line, place);
                drop(line);
                self.moved.notify_all();
                return Some(turn);
            }
            drop(line);
            let off = called_off();
            line = lock(&self.line);
            if off {
                line.waiting.retain(|other| other.order != order);
                drop(line);
                self.moved.notify_all();
                return None;
            }
            line = self
                .moved
                .wait_timeout(line, LOOK)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::thread;

    const SOON: Duration = Duration::from_secs(20);

    fn waiting(line: &Arc<BackupLine>) -> usize {
        lock(&line.line).waiting.len()
    }

    #[test]
    fn two_go_at_once_and_one_somebody_waits_for_goes_ahead_of_timed_ones() {
        let line = Arc::new(BackupLine::default());
        let first = line.try_enter(true, "a").unwrap();
        let second = line.try_enter(true, "b").unwrap();
        assert!(line.try_enter(false, "c").is_none(), "a third waits, whoever asks");
        let (tx, order) = mpsc::channel();
        for (name, timed) in [("timed", true), ("wipe", false)] {
            let (theirs, tx) = (line.clone(), tx.clone());
            let before = waiting(&line);
            thread::spawn(move || {
                let _turn = theirs.enter(timed, name, || false).unwrap();
                tx.send(name).unwrap();
            });
            while waiting(&line) == before {
                thread::sleep(Duration::from_millis(1));
            }
        }
        drop(first);
        assert_eq!(order.recv_timeout(SOON), Ok("wipe"));
        assert_eq!(order.recv_timeout(SOON), Ok("timed"));
        drop(second);
        // They say their name while they still have their turn.
        let until = Instant::now() + SOON;
        while !lock(&line.line).running.is_empty() {
            assert!(Instant::now() < until, "a turn wasn't given back");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn one_called_off_leaves_the_line_and_a_panic_gives_its_turn_back() {
        let line = Arc::new(BackupLine::default());
        let held = [line.try_enter(true, "a").unwrap(), line.try_enter(true, "b").unwrap()];
        let off = Arc::new(AtomicBool::new(false));
        let waiter = {
            let (line, off) = (line.clone(), off.clone());
            thread::spawn(move || line.enter(true, "c", || off.load(Ordering::Relaxed)).is_none())
        };
        off.store(true, Ordering::Relaxed);
        assert!(waiter.join().unwrap());
        assert_eq!(waiting(&line), 0);
        drop(held);
        let theirs = line.clone();
        let _ = thread::spawn(move || {
            let _turn = theirs.enter(true, "a", || false);
            std::panic::resume_unwind(Box::new("a backup went wrong"));
        })
        .join();
        assert!(line.try_enter(true, "a").is_some() && line.try_enter(true, "b").is_some());
        assert!(lock(&line.line).running.is_empty());
    }

    #[test]
    fn a_drive_that_never_answers_does_not_stop_every_other_backup() {
        let line = Arc::new(BackupLine::stuck_after(Duration::from_millis(50)));
        let _hung = [line.try_enter(true, "a").unwrap(), line.try_enter(true, "b").unwrap()];
        assert!(line.enter(true, "c", || false).is_some());
    }

    #[test]
    fn backups_go_on_one_at_a_time_beside_hung_drives_until_one_of_those_answers() {
        let line = Arc::new(BackupLine::stuck_after(Duration::from_millis(300)));
        let mut hung = vec![line.try_enter(true, "a").unwrap(), line.try_enter(true, "b").unwrap()];
        drop(line.enter(true, "c", || false).unwrap());
        // The place stays, so the next ones needn't wait as long again.
        let third = line.try_enter(true, "d").expect("a place beside the hung ones");
        assert!(line.try_enter(true, "e").is_none(), "one place, not any number");
        drop(third);
        drop(hung.pop());
        let again = line.try_enter(true, "b").unwrap();
        assert!(line.try_enter(true, "d").is_none(), "two at once once more");
        drop(again);
    }

    #[test]
    fn a_backup_held_up_by_a_drive_is_named_once_whether_it_is_written_or_waits() {
        let line = Arc::new(BackupLine::stuck_after(Duration::from_millis(300)));
        let hung = [line.try_enter(true, "a").unwrap(), line.try_enter(true, "b").unwrap()];
        {
            let mut line = lock(&line.line);
            let waits = line.place(true, "c");
            line.waiting.push(waits);
        }
        assert!(line.slow().is_empty());
        thread::sleep(Duration::from_millis(320));
        let named = |server: &str, running: bool| (server.to_string(), running);
        assert_eq!(line.slow(), [named("a", true), named("b", true), named("c", false)]);
        assert!(line.slow().is_empty());
        drop(hung);
        lock(&line.line).waiting.clear();
        let _next = line.try_enter(true, "a").unwrap();
        assert!(line.slow().is_empty(), "a new backup starts anew");
    }
}
