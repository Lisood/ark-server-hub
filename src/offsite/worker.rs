use super::*;

// Drop the queue lock before touching the filesystem, sealing keys or calling a provider.
pub(super) fn persist_loop(shared: Arc<Shared>) {
    loop {
        let s = shared.lock();
        if s.written == s.generation {
            if s.closing {
                return;
            }
            drop(shared.wake.wait(s));
            continue;
        }
        let generation = s.generation;
        let saved = s.saved.clone();
        drop(s);
        let result = saved.persist();
        let mut s = shared.lock();
        if let Err(e) = result {
            s.status.check_error = Some(e);
            if s.closing {
                return;
            }
            shared.wait(s, Duration::from_secs(5));
        } else {
            if s.status.check_error.as_deref() == Some(STORE_ERROR) {
                s.status.check_error = None;
            }
            s.written = generation;
            shared.wake.notify_all();
            // A full queue rejects new copies. Shed automatic jobs that can only fail. This thread
            // also runs while paused, outside the window and beside a suspended transfer.
            if s.saved.jobs.len() < LIMIT || s.closing || s.status.checking {
                continue;
            }
            let waiting = s.saved.waiting_auto(s.active.as_ref());
            drop(s);
            let gone: Vec<String> = waiting.into_iter().filter(|j| j.item.gone()).map(|j| j.id).collect();
            let mut s = shared.lock();
            let active = s.active.clone();
            if !s.status.checking && s.saved.shed(&gone, active.as_ref()) > 0 {
                shared.changed(&mut s);
            }
        }
    }
}

pub(super) struct Control {
    shared: Arc<Shared>,
    job: Job,
    settings: Settings,
    interrupted: std::sync::atomic::AtomicBool,
}

fn hour() -> u8 {
    Local::now().hour() as u8
}

fn daily(saved: &mut Saved, h: u8, date: &str) -> bool {
    if !saved.settings.daily_disaster
        || saved.settings.hold(true, h).is_some()
        // Any other day, a later one too, as that was made while the clock ran ahead.
        || saved.last_daily == date
        || saved.jobs.len() >= LIMIT
    {
        return false;
    }
    if !saved.jobs.iter().any(|j| j.item == Item::Disaster) {
        if let Err(e) = saved.enqueue(Item::Disaster, true) {
            saved.note(e);
        }
    }
    saved.last_daily = date.into();
    true
}

impl Control {
    #[cfg(test)]
    pub(super) fn for_test() -> Self {
        let shared = Arc::new(Shared::default());
        let settings = Settings {
            remote: "test-bucket".into(),
            kib_per_second: 0,
            ..Default::default()
        };
        let job = {
            let mut s = shared.lock();
            s.saved.settings = settings.clone();
            s.saved.enqueue(Item::Test, false).unwrap();
            s.saved.jobs[0].clone()
        };
        Self {
            shared,
            job,
            settings,
            interrupted: false.into(),
        }
    }
    pub(super) fn check(&self) -> io::Result<()> {
        let s = self.shared.lock();
        if s.closing
            || s.release_transfer
            || s.saved.paused
            || self.settings.hold(self.job.auto, hour()).is_some()
            || !s.saved.jobs.iter().any(|j| j.id == self.job.id)
        {
            self.interrupted.store(true, std::sync::atomic::Ordering::Relaxed);
            return Err(io::Error::other("Upload interrupted"));
        }
        Ok(())
    }
    // Never hold a live HTTP request while paused. Outside the request we can keep
    // the source, cipher state and completed parts until the next open window.
    pub(super) fn checkpoint(&self) -> io::Result<()> {
        loop {
            let mut s = self.shared.lock();
            let h = hour();
            let hold = self.settings.hold(self.job.auto, h);
            let yield_to_manual = self.job.auto
                && hold.is_some()
                && !s.saved.paused
                && self.settings.hold(false, h).is_none()
                && s.saved.jobs.iter().any(|j| !j.auto);
            if s.closing || s.release_transfer || yield_to_manual || !s.saved.jobs.iter().any(|j| j.id == self.job.id) {
                self.interrupted.store(true, std::sync::atomic::Ordering::Relaxed);
                return Err(io::Error::other("Upload interrupted"));
            }
            if !s.saved.paused && hold.is_none() {
                s.status.waiting = None;
                return Ok(());
            }
            s.status.waiting = Some(hold.unwrap_or("Uploads paused").into());
            self.shared.wait(s, Duration::from_secs(15));
        }
    }

    pub(super) fn request<T>(&self, mut send: impl FnMut() -> Result<T, String>) -> Result<T, String> {
        let before = self.shared.lock().status.sent;
        loop {
            self.checkpoint().map_err(|_| "The upload was interrupted.")?;
            let result = send();
            // Only retry a body that we explicitly interrupted before finishing it.
            // A lost acknowledgement must never be treated as a pause.
            if result.is_ok() || !self.interrupted.swap(false, std::sync::atomic::Ordering::Relaxed) {
                return result;
            }
            self.shared.lock().status.sent = before;
        }
    }
    // A numbered part may be sent again with identical bytes. Never apply this
    // retry policy to a final publication whose acknowledgement may be lost.
    pub(super) fn retry_part<T>(&self, mut send: impl FnMut() -> Result<T, (String, bool)>) -> Result<T, String> {
        let before = self.shared.lock().status.sent;
        for attempt in 0..=2 {
            let mut transient = false;
            let result = self.request(|| {
                send().map_err(|(why, retry)| {
                    transient = retry;
                    why
                })
            });
            if result.is_ok() || !transient || attempt == 2 {
                return result;
            }
            self.shared.lock().status.sent = before;
            let start = Instant::now();
            let delay = Duration::from_secs(if attempt == 0 { 1 } else { 4 });
            while start.elapsed() < delay {
                self.checkpoint().map_err(|_| "Upload interrupted.")?;
                self.shared.wait(
                    self.shared.lock(),
                    delay.saturating_sub(start.elapsed()).min(Duration::from_millis(250)),
                );
            }
        }
        unreachable!()
    }
    pub(super) fn total(&self, size: u64) {
        self.shared.lock().status.total = size;
    }
    pub(super) fn pace(&self, bytes: usize) -> io::Result<()> {
        self.throttle(bytes, true)
    }
    pub(super) fn pace_metadata(&self, bytes: usize) -> io::Result<()> {
        self.throttle(bytes, false)
    }
    fn throttle(&self, bytes: usize, payload: bool) -> io::Result<()> {
        let start = Instant::now();
        let delay = pacing::budget(bytes as u64, self.settings.kib_per_second);
        loop {
            if self.settings.region.is_empty() {
                self.checkpoint()?;
            } else {
                self.check()?;
            }
            let remaining = delay.saturating_sub(start.elapsed());
            let mut s = self.shared.lock();
            if remaining.is_zero() {
                if payload {
                    s.status.sent = s.status.sent.saturating_add(bytes as u64);
                }
                return Ok(());
            }
            self.shared.wait(s, remaining.min(Duration::from_millis(500)));
        }
    }
}

/// The waits between the tries of an automatic copy, in seconds.
const RETRIES: [i64; 4] = [60, 300, 900, 3600];

pub(super) fn choose(saved: &Saved, h: u8, now: i64) -> Result<Job, Option<String>> {
    let mut reason = None;
    // A blocked automatic copy must never prevent a manual request.
    for auto in [false, true] {
        for job in saved.jobs.iter().filter(|j| j.auto == auto) {
            if let Some(why) = saved.settings.hold(auto, h) {
                reason = Some(why.into());
                continue;
            }
            // A time further ahead than any wait was saved while the clock ran ahead.
            if job.retry_at > now && job.retry_at - now <= RETRIES[RETRIES.len() - 1] {
                reason = Some("Waiting to retry a failed transfer".into());
                continue;
            }
            return Ok(job.clone());
        }
    }
    Err(reason)
}

pub(super) fn run(shared: Arc<Shared>) {
    loop {
        let mut s = shared.lock();
        if s.closing {
            return;
        }
        if s.status.checking || s.saved.paused || s.generation != s.written {
            shared.wait(s, Duration::from_secs(30));
            continue;
        }
        let now = Local::now();
        let h = now.hour() as u8;
        if daily(&mut s.saved, h, &now.format("%Y-%m-%d").to_string()) {
            shared.changed(&mut s);
            continue;
        }
        let job = match choose(&s.saved, h, now.timestamp()) {
            Ok(job) => job,
            Err(reason) => {
                s.status.waiting = reason;
                let delay = if s.saved.jobs.is_empty() && !s.saved.settings.daily_disaster {
                    Duration::from_secs(3600)
                } else {
                    Duration::from_secs(15)
                };
                shared.wait(s, delay);
                continue;
            }
        };
        let gap = pacing::delay(s.last_finish, Instant::now(), s.saved.settings.gap_secs);
        if !gap.is_zero() {
            s.status.waiting = Some(format!("Next upload in {} seconds", gap.as_secs() + 1));
            shared.wait(s, gap.min(Duration::from_secs(1)));
            continue;
        }
        let settings = s.saved.settings.clone();
        let keys = s.saved.secrets.clone();
        s.status.waiting = None;
        s.status.active = Some(job.item.label());
        s.active = Some(job.id.clone());
        s.release_transfer = false;
        s.status.sent = 0;
        s.status.total = 0;
        drop(s);
        let control = Control {
            shared: shared.clone(),
            job: job.clone(),
            settings: settings.clone(),
            interrupted: false.into(),
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| transfer::send(&job, &settings, &keys, &control)))
            .unwrap_or_else(|_| Err("Upload worker stopped unexpectedly.".into()));
        // A removed source can never succeed. Don't retry it or spend the upload gap on it.
        let gone = result.is_err() && job.item.gone();
        let mut s = shared.lock();
        s.active = None;
        s.status.waiting = None;
        s.status.active = None;
        s.last_finish = Some(Instant::now());
        shared.wake.notify_all();
        let label = job.item.label();
        let pos = s.saved.jobs.iter().position(|j| j.id == job.id);
        let stopped = pos.is_none() || control.interrupted.load(std::sync::atomic::Ordering::Relaxed) || s.closing;
        // A pause or cancel explains the stop, but not what it left behind. A cancelled job is
        // already off the queue, so report before leaving.
        if let Some(why) = result
            .as_ref()
            .err()
            .filter(|why| stopped && (transfer::leftover(why) || s3::may_be_saved(why)))
        {
            s.saved.note(format!("{label}. {why}"));
            shared.changed(&mut s);
        }
        let Some(pos) = pos else {
            continue;
        };
        if result.is_err() && stopped {
            s.last_finish = None;
            continue;
        }
        let message = match result {
            Ok(key) => {
                s.saved.jobs.remove(pos);
                s.saved.confirm(&job, &key);
                format!("Saved {label} as {key}")
            }
            Err(why)
                if job.auto
                    && !gone
                    && usize::from(job.attempts) < RETRIES.len()
                    && !s3::check_bucket(&why)
                    && !why.starts_with("A copy may already exist") =>
            {
                let j = &mut s.saved.jobs[pos];
                j.attempts += 1;
                j.retry_at = Local::now().timestamp() + RETRIES[j.attempts as usize - 1];
                format!("{label}. {why} Will retry.")
            }
            Err(why) => {
                s.saved.jobs.remove(pos);
                if job.auto && !gone {
                    s.saved.gave_up(&job.item, &why);
                }
                format!("{label}. {why}")
            }
        };
        if gone && s.status.sent == 0 {
            s.last_finish = None;
        }
        s.saved.note(message);
        shared.changed(&mut s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn daily_requires_an_open_window_and_never_duplicates_a_date_or_queued_copy() {
        let mut saved = Saved::default();
        saved.settings.remote = "test-bucket".into();
        assert!(!daily(&mut saved, 3, "2026-11-02"));
        saved.settings.daily_disaster = true;
        assert!(!daily(&mut saved, 9, "2026-11-02"));
        assert!(daily(&mut saved, 2, "2026-11-02"));
        assert!(daily(&mut saved, 2, "2026-11-03"));
        assert_eq!(saved.jobs.len(), 1);
        saved.jobs.clear();
        assert!(!daily(&mut saved, 3, "2026-11-03"));
        // The clock ran ahead and was put right, so the day's copy is made again rather than held back until the 3rd.
        assert!(daily(&mut saved, 3, "2026-11-01"));
        saved.jobs.clear();
        assert!(!daily(&mut saved, 4, "2026-11-01"));
        assert!(daily(&mut saved, 3, "2026-11-04"));
    }
    #[test]
    fn interrupted_part_resends_only_that_part_and_does_not_double_count() {
        let control = Control::for_test();
        let service = Service(control.shared.clone());
        control.pace(1000).unwrap();
        let mut requests = 0;
        control
            .request(|| {
                requests += 1;
                if requests == 1 {
                    control.pace(200).unwrap();
                    service.set_paused(true);
                    assert!(control.pace(100).is_err());
                    service.set_paused(false);
                    return Err("interrupted".into());
                }
                assert_eq!(service.status().sent, 1000);
                control.pace(300).unwrap();
                Ok(())
            })
            .unwrap();
        assert_eq!(requests, 2);
        assert_eq!(service.status().sent, 1300);
        let result: Result<(), String> = control.request(|| {
            requests += 1;
            Err("lost acknowledgement".into())
        });
        assert!(result.is_err());
        assert_eq!(requests, 3);
    }
    #[test]
    fn suspended_transfer_releases_on_cancel_or_when_editing_without_losing_the_job() {
        let control = Control::for_test();
        let service = Service(control.shared.clone());
        service.0.lock().active = Some(control.job.id.clone());
        service.set_paused(true);
        service.release_if_paused();
        assert!(control.checkpoint().is_err());
        assert_eq!(service.0.lock().saved.jobs.len(), 1);
        service.cancel_all();
        assert!(control.checkpoint().is_err());
        assert!(service.0.lock().saved.jobs.is_empty());
    }
    #[test]
    fn pause_cancel_and_metadata_never_advance_payload_progress() {
        let control = Control::for_test();
        let service = Service(control.shared.clone());
        control.pace_metadata(53).unwrap();
        service.set_paused(true);
        assert!(control.pace(100).is_err());
        assert_eq!(service.status().sent, 0);
        service.set_paused(false);
        control.pace(42).unwrap();
        assert_eq!(service.status().sent, 42);
        service.cancel_all();
        assert!(control.pace(11).is_err());
        assert_eq!(service.status().sent, 42);
    }
}
